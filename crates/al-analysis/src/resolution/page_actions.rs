//! The second argument of actionref is a page action, even when the
//! same spelling also names a callable procedure or a promoted alias.
use super::workspace_objects::{ambiguous_sources, receiver_targets};
use crate::queries::Location;
use al_syntax::binding::{ancestors, outermost_name};
use al_syntax::IdentifierText;
use al_workspace::Workspace;
use tree_sitter::Node;
use url::Url;

pub(crate) enum Site<'a> {
    Declaration(Node<'a>),
    Target(Node<'a>),
    Invalid,
}

fn keyword<'s>(section: Node, source: &'s [u8]) -> Option<&'s str> {
    section
        .child_by_field_name("keyword")?
        .utf8_text(source)
        .ok()
}

pub(crate) fn site<'a>(node: Node<'a>, source: &[u8]) -> Option<Site<'a>> {
    let name = outermost_name(node);
    let head = name
        .parent()
        .filter(|n| n.kind() == "parenthesized_block")?;
    let section = head.parent().filter(|n| n.kind() == "object_section")?;
    let kind = keyword(section, source)?;
    let reference = kind.eq_ignore_ascii_case("actionref");
    let anchor = ["addafter", "addbefore", "modify"]
        .iter()
        .any(|k| kind.eq_ignore_ascii_case(k))
        && ancestors(section).any(|n| {
            n.kind() == "object_section"
                && keyword(n, source).is_some_and(|k| k.eq_ignore_ascii_case("actions"))
        });
    if !reference && !anchor && !kind.eq_ignore_ascii_case("action") {
        return None;
    }
    let object = ancestors(section).find(|n| n.kind() == "object_declaration")?;
    if !matches!(
        object.child_by_field_name("kind")?.kind(),
        "kw_page" | "kw_pageextension" | "kw_pagecustomization"
    ) {
        return None;
    }
    let mut cursor = head.walk();
    let mut args = head.named_children(&mut cursor).filter(|n| !n.is_extra());
    let first = args.next()?;
    if anchor {
        return Some(
            if first == name && !head.has_error() && args.next().is_none() {
                Site::Target(object)
            } else {
                Site::Invalid
            },
        );
    }
    if first == name {
        return Some(Site::Declaration(name));
    }
    if reference
        && !head.has_error()
        && args.next()?.kind() == "semicolon"
        && args.next()? == name
        && args.next().is_none()
    {
        return Some(Site::Target(object));
    }
    Some(Site::Invalid)
}

impl Site<'_> {
    pub(crate) fn resolve(
        self,
        workspace: &Workspace,
        uri: &Url,
        text: &str,
        name: &str,
    ) -> Option<Location> {
        let object = match self {
            Self::Declaration(node) => {
                return Some(Location {
                    uri: uri.clone(),
                    range: al_syntax::ts_range_to_syntax(&node.range(), text.as_bytes()).into(),
                })
            }
            Self::Target(object) => object,
            Self::Invalid => return None,
        };
        let mut matches = Vec::new();
        collect_actions(object, text, uri, name, &mut matches);
        if let Some(base) = al_syntax::extension_target(object, text.as_bytes()) {
            let targets = receiver_targets(workspace, Some(uri), &base.reference(), "Page");
            if targets.len() > 1 || ambiguous_sources(workspace, &targets) {
                return None;
            }
            if let Some((path, info)) = targets.first().and_then(|t| t.source()) {
                let entry = workspace.file_index.cached_parse_entry(path)?;
                let page = entry
                    .1
                    .root_node()
                    .named_descendant_for_byte_range(info.range.start_byte, info.range.end_byte)?;
                collect_actions(
                    page,
                    &entry.0,
                    &Url::from_file_path(path).ok()?,
                    name,
                    &mut matches,
                );
            }
        }
        let [only]: [Location; 1] = matches.try_into().ok()?;
        Some(only)
    }
}

fn collect_actions(object: Node, text: &str, uri: &Url, name: &str, matches: &mut Vec<Location>) {
    // The document outline already handles quoted action names, recovered
    // headers and UTF-16 selections. Only actual actions can be promoted.
    let mut pending = al_syntax::symbols::extract_document_symbols_under(object, text);
    while let Some(symbol) = pending.pop() {
        if symbol.kind == al_syntax::SyntaxSymbolKind::Event
            && symbol
                .detail
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("action"))
            && symbol.name.is_identifier(name)
        {
            matches.push(Location {
                uri: uri.clone(),
                range: symbol.selection_range.into(),
            });
        }
        pending.extend(symbol.children.unwrap_or_default());
    }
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

    #[test]
    fn promoted_action_and_qualified_procedure_are_separate() {
        check(&[
            (
                "Worker",
                "P",
                "codeunit 50101 Worker { procedure Inspect() begin end; }",
            ),
            (
                "Shelf",
                "AAP",
                r#"page 50100 Shelf
{
    actions
    {
        area(Processing) { action(Inspect) { } }
        area(Promoted) { actionref(Shortcut; Inspect) { } }
    }
    trigger OnOpenPage()
    var
        Service: Codeunit Worker;
    begin
        Service.Inspect();
    end;
}"#,
            ),
        ]);
    }

    #[test]
    fn action_targets_are_scoped_to_the_page_and_its_base() {
        check(&[
            ("Pages", "AABB", r#"page 50100 "Shelf Card" {
    actions {
        area(Processing) { action("Inspect") { } }
        area(Promoted) { actionref(Shortcut; /* target */ iNSPECT) { } }
    }
}
page 50101 Other {
    actions {
        area(Processing) { action(Inspect) { } }
        area(Promoted) { actionref(Shortcut; "inspect") { } }
    }
}"#),
            ("Inherited", "AA", r#"pageextension 50102 More extends "shelf CARD" {
    actions {
        addafter(Inspect) { action(Preview) { } }
        addlast(Promoted) { ActionRef(Quick; "INSPECT") { } }
    }
}"#),
            ("Local", "CC", r#"pageextension 50103 Extra extends Empty {
    actions {
        addlast(Processing) { action(Inspect) { } }
        addlast(Promoted) { actionref(Quick; inspect) { } }
    }
}
page 50104 Empty { }"#),
            ("Alias", "D-", r#"page 50105 Aliases {
    actions {
        area(Processing) { action(PrintList) { } }
        area(Promoted) { actionref(Inspect; PrintList) { } actionref(Bad; Inspect) { } }
    }
}"#),
            ("Missing", "-", "pageextension 50106 Missing extends Unknown { actions { addlast(Promoted) { actionref(Quick; Inspect) { } } } }"),
            ("Duplicate", "EF-", "page 50107 Duplicate { actions { area(Processing) { action(Inspect) { } action(INSPECT) { } } area(Promoted) { actionref(Quick; inspect) { } } } }"),
            ("Conflict", "G-", r#"pageextension 50109 Conflict extends Other {
    actions {
        addlast(Processing) { action(Inspect) { } }
        addlast(Promoted) { actionref(Quick; Inspect) { } }
    }
}"#),
            ("First", "H", "page 50110 Repeated { actions { area(Processing) { action(Inspect) { } } } }"),
            ("Second", "", "page 50111 Repeated { }"),
            ("Unclear", "-", "pageextension 50112 Unclear extends Repeated { actions { addlast(Promoted) { actionref(Quick; Inspect) { } } } }"),
            ("Worker", "P", "codeunit 50108 Worker { procedure Inspect() begin end; }"),
        ]);
    }

    // Each letter groups occurrences of Inspect, declaration first.
    // A dash marks a target that must not bind or start an edit.
    fn check(files: &[(&str, &str, &str)]) {
        let ws = Workspace::new();
        let mut sites = Vec::new();
        for &(file, groups, text) in files {
            let uri = Url::parse(&format!("file:///ws/{file}.al")).unwrap();
            ws.documents.open(uri.clone(), text.into()).unwrap();
            ws.file_index
                .add_file(uri.to_file_path().unwrap(), text.into());
            assert!(
                !al_syntax::AlParser::parse_quick(text)
                    .tree
                    .root_node()
                    .has_error(),
                "{file}"
            );
            let mut labels = groups.chars();
            for (line, row) in text.lines().enumerate() {
                for (column, _) in row.to_ascii_lowercase().match_indices("inspect") {
                    let quoted = usize::from(row[..column].ends_with('"'));
                    let pos = |character| Position {
                        line: line as u32,
                        character: character as u32,
                    };
                    let range = Range {
                        start: pos(column - quoted),
                        end: pos(column + 7 + quoted),
                    };
                    sites.push((labels.next().unwrap(), uri.clone(), range));
                }
            }
            assert_eq!(labels.next(), None, "{file}");
        }
        for (group, uri, span) in &sites {
            let at = Position {
                character: span.start.character + 2,
                ..span.start
            };
            let def = definition(&ws, uri, at).unwrap();
            let refs = references(&ws, uri, at, true).unwrap();
            let uses = references(&ws, uri, at, false).unwrap();
            let edit = rename(&ws, uri, at, "Review Job").unwrap();
            let selection = prepare_rename(&ws, uri, at);
            if *group == '-' {
                assert!(
                    def.is_none()
                        && refs.is_empty()
                        && uses.is_empty()
                        && edit.is_none()
                        && selection.is_none(),
                    "{uri} {at:?} {def:?} {refs:?} {edit:?}"
                );
                continue;
            }
            let expected: Vec<_> = sites.iter().filter(|(key, _, _)| key == group).collect();
            let def = def.unwrap_or_else(|| panic!("missing definition at {uri} {at:?}"));
            assert_eq!(def.len(), 1);
            assert_eq!(
                (&def[0].uri, def[0].range),
                (&expected[0].1, expected[0].2),
                "{uri} {at:?}"
            );
            assert_eq!(selection.unwrap().0, *span);
            let edits: std::collections::HashMap<_, _> =
                edit.unwrap().changes.into_iter().collect();
            assert_eq!(
                edits.values().map(Vec::len).sum::<usize>(),
                expected.len(),
                "{uri} {at:?} {edits:?}"
            );
            assert_eq!(refs.len(), expected.len(), "{uri} {at:?} {refs:?}");
            assert_eq!(uses.len(), expected.len() - 1, "{uri} {at:?} {uses:?}");
            for (i, (_, file, range)) in expected.into_iter().enumerate() {
                let matches = |r: &Location| &r.uri == file && r.range == *range;
                assert!(refs.iter().any(matches));
                assert_eq!(uses.iter().any(matches), i != 0);
                assert!(
                    edits[file]
                        .iter()
                        .any(|e| e.range == *range && e.new_text == r#""Review Job""#),
                    "{edits:?}"
                );
            }
        }
    }
}
