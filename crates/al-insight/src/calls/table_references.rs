//! Table names that only the source of an object states: `Database::X`
//! arguments, XMLport table elements and the `TableRelation` of a page or
//! report control or of a base field that a table extension modifies.
//! `SymbolReference.json` has none of them.

use super::CompactString;
use al_syntax::{name_without_namespace, IdentifierText};
use tree_sitter::Node;

/// How the source names the table.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TableReferenceKind {
    /// `Database::"Sales Header"`.
    DatabaseId,
    /// `tableelement(Name; "Sales Header")` of an XMLport.
    TableElement,
    /// `TableRelation = "Sales Header"` outside a field declaration.
    Relation,
}

/// One table that an object names in its source.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct TableReference {
    pub table: CompactString,
    pub kind: TableReferenceKind,
    /// The procedure, table element or control that holds the name. Empty for
    /// a name outside all of them.
    pub within: CompactString,
}

/// The table references of the object declared at `object`, each kind, table
/// and place once, sorted.
pub fn table_references_in_node(object: Node<'_>, source: &[u8]) -> Vec<TableReference> {
    let in_table = object
        .child_by_field_name("kind")
        .is_some_and(|kind| matches!(kind.kind(), "kw_table" | "kw_tableextension"));
    let mut references = Vec::new();
    let mut stack = vec![(object, CompactString::default(), false)];
    while let Some((node, within, modified)) = stack.pop() {
        let mut inside = within;
        let mut modified = modified;
        let mut add = |table: &str, kind, within: &CompactString| {
            if !table.is_empty() {
                references.push(TableReference {
                    table: table.into(),
                    kind,
                    within: within.clone(),
                });
            }
        };
        match node.kind() {
            "procedure_declaration" | "trigger_declaration" => {
                if let Some(name) = node.child_by_field_name("name") {
                    inside = unquoted(name, source);
                }
            }
            "object_section" if section_keyword(node, source).is_identifier("modify") => {
                modified = true;
                if let Some((name, _)) = section_arguments(node) {
                    inside = unquoted(name, source);
                }
            }
            "object_section" => {
                if let Some((name, Some(table))) = section_arguments(node) {
                    inside = unquoted(name, source);
                    if section_keyword(node, source).is_identifier("tableelement") {
                        let table = object_name(table.utf8_text(source).unwrap_or_default());
                        add(&table, TableReferenceKind::TableElement, &inside);
                    }
                }
            }
            // The fields of a table and of a table extension keep their relation
            // in the symbol entry. A modified base field does not.
            "property_assignment" if !in_table || modified => {
                let name = node
                    .child_by_field_name("name")
                    .and_then(|name| name.utf8_text(source).ok());
                if name.is_some_and(|name| name.is_identifier("TableRelation")) {
                    if let Some((_, value)) = node
                        .utf8_text(source)
                        .ok()
                        .and_then(|text| text.split_once('='))
                    {
                        let value = value.trim().trim_end_matches(';');
                        for table in crate::analysis::extract_table_relation_tables(value) {
                            add(table, TableReferenceKind::Relation, &inside);
                        }
                    }
                }
            }
            // A list in square brackets holds `Database`, `::` and the name as
            // plain tokens. Elsewhere `::` opens a scope suffix.
            _ if node.child_count() == 0 && node.utf8_text(source) == Ok("::") => {
                let qualifier = node
                    .prev_sibling()
                    .or_else(|| node.parent().and_then(|suffix| suffix.prev_sibling()))
                    .and_then(|before| before.utf8_text(source).ok());
                if qualifier.is_some_and(|word| word.is_identifier("Database")) {
                    if let Ok(rest) = std::str::from_utf8(&source[node.end_byte()..]) {
                        let table = object_name(leading_object_name(rest));
                        add(&table, TableReferenceKind::DatabaseId, &inside);
                    }
                }
            }
            _ => {}
        }
        let mut cursor = node.walk();
        stack.extend(
            node.children(&mut cursor)
                .map(|child| (child, inside.clone(), modified)),
        );
    }
    references.sort();
    references.dedup();
    references
}

/// The tables the data items of a report or query read, in document order.
pub fn data_item_tables_in_node(object: Node<'_>, source: &[u8]) -> Vec<String> {
    let mut found = Vec::new();
    let mut stack = vec![object];
    while let Some(node) = stack.pop() {
        if matches!(node.kind(), "procedure_declaration" | "trigger_declaration") {
            continue;
        }
        if node.kind() == "object_section"
            && section_keyword(node, source).is_identifier("dataitem")
        {
            if let Some((_, Some(table))) = section_arguments(node) {
                let table = object_name(table.utf8_text(source).unwrap_or_default());
                found.push((node.start_byte(), table.into_owned()));
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    found.sort();
    found.into_iter().map(|(_, table)| table).collect()
}

/// The object name that `text` starts with, with its namespace and quotes:
/// `Microsoft.Sales.Document."Sales Header"`.
pub(crate) fn leading_object_name(text: &str) -> &str {
    let text = text.trim_start();
    let mut end = 0;
    loop {
        let rest = &text[end..];
        let segment = if rest.starts_with('"') {
            // `""` inside the quotes is an escaped quote.
            let mut quotes = rest.match_indices('"').skip(1).peekable();
            loop {
                match quotes.next() {
                    Some((at, _)) if quotes.next_if(|(next, _)| *next == at + 1).is_some() => {}
                    Some((at, _)) => break at + 1,
                    None => return &text[..end],
                }
            }
        } else {
            rest.find(|c: char| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(rest.len())
        };
        end += segment;
        let continues = text[end..].strip_prefix('.').is_some_and(|after| {
            after.starts_with(|c: char| c.is_alphanumeric() || c == '_' || c == '"')
        });
        if segment == 0 || !continues {
            return &text[..end];
        }
        end += 1;
    }
}

/// `Microsoft.Sales.Document."Sales Header"` as `Sales Header`.
fn object_name(written: &str) -> std::borrow::Cow<'_, str> {
    name_without_namespace(written).unquote_identifier()
}

fn section_keyword<'a>(section: Node<'_>, source: &'a [u8]) -> &'a str {
    section
        .child(0)
        .and_then(|word| word.utf8_text(source).ok())
        .unwrap_or_default()
}

/// `Name` and `Source` of `keyword(Name; Source)`.
fn section_arguments(section: Node<'_>) -> Option<(Node<'_>, Option<Node<'_>>)> {
    let mut cursor = section.walk();
    let head = section
        .children(&mut cursor)
        .find(|child| child.kind() == "parenthesized_block")?;
    let mut cursor = head.walk();
    let mut names = head
        .named_children(&mut cursor)
        .filter(|child| child.kind() != "semicolon");
    let first = names.next()?;
    Some((first, names.last()))
}

fn unquoted(node: Node<'_>, source: &[u8]) -> CompactString {
    node.utf8_text(source)
        .unwrap_or_default()
        .unquote_identifier()
        .as_ref()
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Data Privacy Mgmt, Report Selections and Config. Package Management of
    /// Base Application 28.3 name tables in these forms.
    #[test]
    fn database_references_are_found_in_every_position() {
        let source = r#"codeunit 50100 Test
{
    procedure Listed()
    begin
        if Id in [Database::Item, DATABASE::"Sales Header", Database::Microsoft.Sales.Document."Sales Line"] then
            exit;
    end;

    procedure Labelled()
    begin
        case Id of
            Database::Microsoft.Sales.Document."Sales Header", Database::Vendor:
                exit;
            Database::Customer .. Database::Microsoft.Inventory.Item.Item:
                exit;
        end;
    end;

    procedure Passed()
    begin
        Open(Database::Microsoft.Finance."Cust. ""A"" Entry");
        Open(Codeunit::"Sales-Post");
    end;
}
"#;
        let tree = al_syntax::AlParser::parse_quick(source).tree;
        let object = tree.root_node().named_child(0).unwrap();
        let found: Vec<_> = table_references_in_node(object, source.as_bytes())
            .into_iter()
            .map(|reference| format!("{} in {}", reference.table, reference.within))
            .collect();
        assert_eq!(
            found,
            [
                r#"Cust. "A" Entry in Passed"#,
                "Customer in Labelled",
                "Item in Labelled",
                "Item in Listed",
                "Sales Header in Labelled",
                "Sales Header in Listed",
                "Sales Line in Listed",
                "Vendor in Labelled",
            ]
        );
    }

    /// Serv. Cash Flow Forecast Entry of Base Application adds "Service Header"
    /// to the relation of a base field.
    #[test]
    fn a_modified_base_field_relates_to_its_tables() {
        let source = r#"tableextension 50100 Test extends "Cash Flow Forecast Entry"
{
    fields
    {
        modify("Source No.")
        {
            TableRelation = if ("Source Type" = const("Service Orders")) "Service Header"."No." else Job;
        }
        field(50100; Owner; Code[20])
        {
            TableRelation = Employee;
        }
    }
}
"#;
        let tree = al_syntax::AlParser::parse_quick(source).tree;
        let object = tree.root_node().named_child(0).unwrap();
        let found: Vec<_> = table_references_in_node(object, source.as_bytes())
            .into_iter()
            .map(|reference| format!("{} in {}", reference.table, reference.within))
            .collect();
        assert_eq!(found, ["Job in Source No.", "Service Header in Source No."]);
    }
}
