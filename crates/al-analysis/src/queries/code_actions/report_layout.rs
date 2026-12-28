//! Move a report's legacy layouts together. AL0706 disallows mixing the
//! old properties with rendering, and AL0721 requires a named default.

use std::collections::{HashMap, HashSet};

use al_syntax::{identifier_key, IdentifierText};
use tree_sitter::Node;
use url::Url;

use super::sections::{
    append_members, argument, block, fresh_name, insert_members, property_name, remove_property,
    section_is, single_value,
};
use super::{
    quote_identifier_value, single_edit_ws, ActionScope, CodeActionEntry, CodeActionKind, TextEdit,
};

struct Layout<'a, 'tree> {
    property: Node<'tree>,
    kind: &'static str,
    path: &'a str,
    name: String,
}

fn layout_kind(property: &str) -> Option<&'static str> {
    if property.eq_ignore_ascii_case("RDLCLayout") {
        Some("RDLC")
    } else if property.eq_ignore_ascii_case("WordLayout") {
        Some("Word")
    } else if property.eq_ignore_ascii_case("ExcelLayout") {
        Some("Excel")
    } else {
        None
    }
}

fn layout_path<'a>(prop: Node<'_>, text: &'a str) -> Option<&'a str> {
    let path = single_value(prop, text)?;
    (prop.child_by_field_name("value")?.kind() == "string" && path != "''").then_some(path)
}

/// Existing layouts can occur in partially migrated files. Index their
/// identifiers and files, so a repair will not reuse a name or write the
/// same layout file twice (AL0835).
#[derive(Default)]
struct Rendering<'a> {
    names: HashSet<String>,
    files: HashMap<&'a str, (String, &'a str)>,
}

impl<'a> Rendering<'a> {
    fn read(&mut self, section: Node<'_>, text: &'a str) -> Option<()> {
        let body = section.child_by_field_name("body")?;
        let mut cursor = body.walk();
        for node in body.named_children(&mut cursor) {
            if conditional(node, text) {
                return None;
            }
            if !section_is(node, text, "layout") {
                continue;
            }
            let name = argument(node, text, 0)?;
            if !self.names.insert(identifier_key(&name)) {
                return None;
            }
            let mut file = None;
            let mut kind = None;
            let details = node.child_by_field_name("body")?;
            let mut fields = details.walk();
            for prop in details.named_children(&mut fields) {
                if conditional(prop, text) {
                    return None;
                }
                if prop.kind() != "property_assignment" {
                    continue;
                }
                let field = property_name(prop, text)?;
                if field.eq_ignore_ascii_case("LayoutFile") {
                    if file.replace(layout_path(prop, text)?).is_some() {
                        return None;
                    }
                } else if field.eq_ignore_ascii_case("Type")
                    && kind.replace(single_value(prop, text)?).is_some()
                {
                    return None;
                }
            }
            if let Some(path) = file {
                if self
                    .files
                    .insert(path, (quote_identifier_value(&name), kind?))
                    .is_some()
                {
                    return None;
                }
            }
        }
        Some(())
    }

    fn add(&mut self, layout: &mut Layout<'a, '_>, members: &mut String) -> Option<()> {
        if let Some((name, kind)) = self.files.get(layout.path) {
            if !kind.eq_ignore_ascii_case(layout.kind) {
                return None;
            }
            layout.name.clone_from(name);
        } else {
            layout.name = fresh_name(&mut self.names, &format!("{}Layout", layout.kind), "");
            self.files
                .insert(layout.path, (layout.name.clone(), layout.kind));
            members.push_str(&block(
                &format!("layout({})", layout.name),
                &format!("Type = {};\nLayoutFile = {};\n", layout.kind, layout.path),
            ));
        }
        Some(())
    }
}

fn conditional(node: Node<'_>, text: &str) -> bool {
    node.kind() == "inactive_code"
        || (node.kind() == "directive"
            && node
                .utf8_text(text.as_bytes())
                .is_ok_and(|v| v.trim_start().to_ascii_lowercase().starts_with("#if")))
}

pub(super) fn convert(
    uri: &Url,
    text: &str,
    scope: ActionScope<'_>,
) -> Option<Vec<CodeActionEntry>> {
    let selected = scope.property?;
    let name = property_name(selected, text)?;
    if layout_kind(name).is_none() && !name.eq_ignore_ascii_case("DefaultLayout") {
        return None;
    }
    let report = scope.object?;
    let body = report.child_by_field_name("body")?;
    if report.child_by_field_name("kind")?.kind() != "kw_report"
        || selected.parent()? != body
        || body.has_error()
    {
        return None;
    }

    let mut layouts = Vec::<Layout>::new();
    let mut legacy_default = None;
    let mut named_default = None;
    let mut rendering = None;
    let mut last_metadata = None;
    let mut cursor = body.walk();
    for node in body.named_children(&mut cursor) {
        if conditional(node, text) {
            return None;
        }
        if section_is(node, text, "rendering") {
            if rendering.replace(node).is_some() {
                return None;
            }
        } else if section_is(node, text, "dataset") || section_is(node, text, "requestpage") {
            last_metadata = Some(node);
        } else if node.kind() == "property_assignment" {
            last_metadata = Some(node);
            let key = property_name(node, text)?;
            if let Some(kind) = layout_kind(key) {
                let path = layout_path(node, text)?;
                if layouts.iter().any(|l| l.kind == kind) {
                    return None;
                }
                layouts.push(Layout {
                    property: node,
                    kind,
                    path,
                    name: String::new(),
                });
            } else if key.eq_ignore_ascii_case("DefaultLayout") {
                if legacy_default
                    .replace((node, single_value(node, text)?))
                    .is_some()
                {
                    return None;
                }
            } else if key.eq_ignore_ascii_case("DefaultRenderingLayout")
                && named_default.replace(single_value(node, text)?).is_some()
            {
                return None;
            }
        }
    }
    let first = layouts.first()?.property;
    let mut taken = Rendering::default();
    if let Some(section) = rendering {
        taken.read(section, text)?;
    }
    let mut members = String::new();
    for layout in &mut layouts {
        taken.add(layout, &mut members)?;
    }

    let mut edits = Vec::new();
    if !members.is_empty() {
        edits.push(if let Some(section) = rendering {
            append_members(text, section, &members)?
        } else {
            // AL0926 fixes the order as dataset, requestpage, rendering,
            // labels, then code. Keep trailing comments on the same line.
            let last = last_metadata?;
            let mut next = last.next_named_sibling();
            while let Some(node) = next {
                if !node.is_extra() || node.start_position().row != last.end_position().row {
                    break;
                }
                next = node.next_named_sibling();
            }
            insert_members(text, report, next, &block("rendering", &members))?
        });
    }
    let default_slot = legacy_default.map_or(first, |(prop, _)| prop);
    for layout in &layouts {
        if named_default.is_some() || layout.property != default_slot {
            edits.push(remove_property(text, layout.property));
        }
    }
    const TITLE: &str = "Convert legacy layout properties to rendering section";
    let finish = |title: String, mut edits: Vec<TextEdit>| {
        edits.sort_unstable_by_key(|e| (e.range.start.line, e.range.start.character));
        CodeActionEntry {
            title,
            kind: CodeActionKind::Refactor,
            edit: Some(single_edit_ws(uri, edits)),
            is_preferred: false,
        }
    };
    if let Some(named) = named_default {
        let named = named.unquote_identifier();
        if !taken.names.contains(&identifier_key(&named)) {
            return None;
        }
        if let Some((old, kind)) = legacy_default {
            // Two layouts can share a type. Only remove an explicit default
            // when both properties resolve to the same layout after merging.
            let chosen = layouts.iter().find(|l| kind.eq_ignore_ascii_case(l.kind))?;
            if !chosen.name.unquote_identifier().is_identifier(&named) {
                return None;
            }
            edits.push(remove_property(text, old));
        }
        return Some(vec![finish(TITLE.into(), edits)]);
    }

    let range = al_syntax::ts_range_to_syntax(&default_slot.range(), text.as_bytes()).into();
    let mut choices = Vec::new();
    for layout in &layouts {
        if legacy_default.is_some_and(|(_, kind)| !kind.eq_ignore_ascii_case(layout.kind)) {
            continue;
        }
        let title = if legacy_default.is_none() && layouts.len() > 1 {
            format!("{TITLE} (default: {})", layout.kind)
        } else {
            TITLE.into()
        };
        let mut choice = edits.clone();
        choice.push(TextEdit {
            range,
            new_text: format!("DefaultRenderingLayout = {};", layout.name),
        });
        choices.push(finish(title, choice));
    }
    Some(choices)
}

#[cfg(test)]
mod tests {
    use super::super::{source_actions, test_support::open_doc, Range};
    use super::*;
    use al_workspace::Workspace;

    fn conversions(source: &str, at: &str) -> Vec<CodeActionEntry> {
        let ws = Workspace::new();
        let uri = Url::parse("file:///Report.al").unwrap();
        open_doc(&ws, &uri, source);
        let prefix = source.split_once(at).unwrap().0;
        let pos = super::super::Position {
            line: prefix.matches('\n').count() as u32,
            character: prefix.rsplit('\n').next().unwrap().encode_utf16().count() as u32,
        };
        source_actions(
            &ws,
            &uri,
            Range {
                start: pos,
                end: pos,
            },
        )
        .into_iter()
        .filter(|a| a.title.contains("rendering"))
        .collect()
    }

    fn converted(source: &str, at: &str) -> String {
        let actions = conversions(source, at);
        let [action] = actions.as_slice() else {
            panic!("expected a single layout edit at {at:?}, got {actions:?}")
        };
        let updated = super::super::test_support::assert_action_applies_cleanly(
            source,
            action,
            "report layout conversion",
        );
        assert!(conversions(&updated, "LayoutFile").is_empty(), "{updated}");
        updated
    }

    #[test]
    fn report_layout_keeps_the_other_object_and_edits_only_the_selected_properties() {
        let prefix =
            "namespace Example;\r\nreport 50110 First { RDLCLayout = './First.rdlc'; }\r\n";
        let source = format!("{prefix}report 50111 Second {{ Caption = '📦'; WordLayout = './O''Brien.docx'; UsageCategory = ReportsAndAnalysis; // keep\r\n    DefaultLayout = Word;\r\n    dataset {{ }}\r\n}}");
        let updated = converted(&source, "WordLayout");
        assert!(updated.starts_with(prefix), "{updated}");
        assert!(
            updated.contains("Caption = '📦'; UsageCategory = ReportsAndAnalysis; // keep"),
            "{updated}"
        );
        assert!(
            updated.contains("DefaultRenderingLayout = WordLayout;"),
            "{updated}"
        );
        assert!(
            updated.contains("LayoutFile = './O''Brien.docx';"),
            "{updated}"
        );
        assert!(!updated.contains("DefaultLayout ="), "{updated}");
        assert!(!updated.replace("\r\n", "").contains('\n'));
        assert!(updated.ends_with('}'));
    }

    #[test]
    fn report_layout_orders_rendering_after_requestpage_and_before_labels_and_code() {
        let source = "report 50112 R\n{\n\tDefaultLayout = Word; // chosen\n\tRDLCLayout = './R.rdlc';\n\tWordLayout =\n\t\t'./W.docx'; // keep\n\tExcelLayout = './E.xlsx';\n\tdataset { }\n\trequestpage { layout { } } // options\n\t// captions\n\tlabels { Status = 'Ready'; }\n\ttrigger OnPreReport()\n\tbegin\n\tend;\n}";
        let updated = converted(source, "ExcelLayout");
        assert!(
            updated.contains("DefaultRenderingLayout = WordLayout; // chosen"),
            "{updated}"
        );
        assert!(
            updated.contains("// options\n\trendering\n\t{\n\t\tlayout("),
            "{updated}"
        );
        assert!(
            updated.contains("\n\t}\n\t// captions\n\tlabels"),
            "{updated}"
        );
        assert!(updated.contains("// keep"));
        for (kind, path) in [("RDLC", "R.rdlc"), ("Word", "W.docx"), ("Excel", "E.xlsx")] {
            assert!(
                updated.contains(&format!("Type = {kind};\n\t\t\tLayoutFile = './{path}';")),
                "{updated}"
            );
        }
        for cursor in ["WordLayout", "DefaultLayout", "RDLCLayout", "'./W.docx'"] {
            assert_eq!(converted(source, cursor), updated);
        }
    }

    #[test]
    fn report_layout_preserves_existing_named_defaults_and_avoids_case_insensitive_collisions() {
        let source = r#"report 50113 Merge
{
    DefaultRenderingLayout = "Chosen Copy";
    WordLayout = './Extra.docx';
    dataset { }
    rendering { layout("wOrDlAyOuT") { Type = Word; LayoutFile = './Old.docx'; } layout("Chosen Copy") { Type = RDLC; LayoutFile = './Chosen.rdlc'; } }
}"#;
        let updated = converted(source, "WordLayout =");
        assert_eq!(updated.matches("DefaultRenderingLayout").count(), 1);
        assert!(updated.contains(r#"DefaultRenderingLayout = "Chosen Copy";"#));
        assert!(updated.contains("layout(WordLayout2)"), "{updated}");
        assert_eq!(updated.matches("rendering").count(), 1);
        assert_eq!(updated.matches("LayoutFile").count(), 3);
    }

    #[test]
    fn report_layout_requires_both_defaults_to_resolve_to_the_same_file() {
        let source = r#"report 50115 R {
    WordLayout = 'W.docx';
    DefaultLayout = wOrD;
    DefaultRenderingLayout = "coPy A"; // keep
    rendering { layout("Copy A") { Type = Word; LayoutFile = 'W.docx'; } }
}"#;
        let updated = converted(source, "WordLayout");
        assert_eq!(
            updated,
            source.replace(
                "    WordLayout = 'W.docx';\n    DefaultLayout = wOrD;\n",
                ""
            )
        );
        for conflict in [
            source.replacen("W.docx", "Other.docx", 1),
            source.replace("wOrD", "Excel"),
            source
                .replace("Type = Word", "Type = RDLC")
                .replace("LayoutFile = 'W.docx'", "LayoutFile = 'R.rdlc'"),
        ] {
            assert!(
                conversions(&conflict, "WordLayout").is_empty(),
                "{conflict}"
            );
        }
    }

    #[test]
    fn report_layout_declines_ambiguous_or_unfinished_files() {
        for fields in [
            "Type = Excel; Type = Word; LayoutFile = 'W.docx';",
            "Type = Word; LayoutFile = 'W.docx'; LayoutFile = 'B.docx';",
            "Type = Word; LayoutFile = Path;",
            "Type = Word; LayoutFile = '';",
        ] {
            let source = format!("report 50116 R {{ WordLayout = 'W.docx'; rendering {{ layout(A) {{ {fields} }} }} }}");
            assert!(conversions(&source, "WordLayout").is_empty(), "{source}");
        }
        assert!(conversions("report 50116 R { WordLayout = ''; }", "WordLayout").is_empty());
    }

    #[test]
    fn report_layout_does_not_guess_a_default_for_ambiguous_legacy_reports() {
        let source = "report 50114 Choices { RDLCLayout = './R.rdlc'; WordLayout = './W.docx'; dataset { } }";
        let actions = conversions(source, "RDLCLayout");
        assert_eq!(actions.len(), 2, "{actions:?}");
        for kind in ["RDLC", "Word"] {
            let action = actions.iter().find(|a| a.title.contains(kind)).unwrap();
            let updated = super::super::test_support::assert_action_applies_cleanly(
                source,
                action,
                "explicit default",
            );
            assert!(
                updated.contains(&format!("DefaultRenderingLayout = {kind}Layout;")),
                "{updated}"
            );
            assert_eq!(updated.matches("LayoutFile").count(), 2);
        }
    }

    #[test]
    fn report_layout_requires_a_real_property_on_the_current_report() {
        for (source, mark) in [
            ("report 50112 R {\n    RDLCLayout = './R.rdlc';\n    Caption = 'WordLayout';\n}", "Caption"),
            ("report 50112 R {\n    // WordLayout = './W.docx';\n    RDLCLayout = './R.rdlc';\n}", "//"),
            ("report 50112 R {\n    RDLCLayout = './R.rdlc';\n    dataset {}\n}", "dataset"),
            ("report 50112 R {\n#if DEBUG\n    RDLCLayout = './A.rdlc';\n#else\n    RDLCLayout = './B.rdlc';\n#endif\n}", "B.rdlc"),
            ("report 50112 R {\n    RDLCLayout = './R.rdlc';\n    DefaultLayout = Excel;\n}", "RDLCLayout"),
            ("report 50112 R {\n    RDLCLayout = './R.rdlc';\n    RDLCLayout = './R2.rdlc';\n}", "RDLCLayout"),
            ("report 50112 R {\n    RDLCLayout = './R.rdlc';\n    requestpage { Caption = 'Current'; }\n}", "Caption"),
            ("report 50112 R {\n    RDLCLayout = './R.rdlc';\n    labels { WordLayout = 'Only a label'; }\n}", "WordLayout"),
        ] {
            assert!(conversions(source,mark).is_empty(),"{mark}: {source}");
        }
    }

    #[test]
    fn report_layout_conversion_offered_for_rdlc_layout() {
        let ws = Workspace::new();

        let al_code = r#"report 50100 "My Report"
{
    RDLCLayout = 'MyReport.rdlc';

    dataset
    {
    }
}
"#;
        let uri = Url::parse("file:///test/MyReport.al").unwrap();
        open_doc(&ws, &uri, al_code);

        // Cursor on the RDLCLayout line (line 2)
        let range = Range {
            start: super::super::Position {
                line: 2,
                character: 4,
            },
            end: super::super::Position {
                line: 2,
                character: 4,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let layout_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.to_lowercase().contains("rendering"))
            .collect();

        assert!(
            !layout_actions.is_empty(),
            "Should offer rendering section conversion"
        );

        let edit = layout_actions[0].edit.as_ref().expect("should have edit");
        let (_, edits) = &edit.changes[0];

        let updated = super::super::test_support::apply_text_edits(al_code, edits);
        assert!(!updated.contains("RDLCLayout = 'MyReport.rdlc'"));
        assert!(
            updated.contains("DefaultRenderingLayout = RDLCLayout;"),
            "{updated}"
        );
        assert!(updated.contains("rendering"));
        assert!(updated.contains("layout(RDLCLayout)"));
        assert!(updated.contains("LayoutFile = 'MyReport.rdlc';"));
        assert!(updated.contains("Type = RDLC;"));
    }

    #[test]
    fn report_layout_conversion_offered_for_word_layout() {
        let ws = Workspace::new();

        let al_code = r#"report 50100 "My Report"
{
    WordLayout = 'MyReport.docx';

    dataset
    {
    }
}
"#;
        let uri = Url::parse("file:///test/MyReportWord.al").unwrap();
        open_doc(&ws, &uri, al_code);

        // Cursor on the WordLayout line (line 2)
        let range = Range {
            start: super::super::Position {
                line: 2,
                character: 4,
            },
            end: super::super::Position {
                line: 2,
                character: 4,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let layout_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.to_lowercase().contains("rendering"))
            .collect();

        assert!(
            !layout_actions.is_empty(),
            "Should offer rendering section conversion for WordLayout"
        );

        let edit = layout_actions[0].edit.as_ref().unwrap();
        let (_, edits) = &edit.changes[0];
        let inserted: String = edits.iter().map(|e| e.new_text.as_str()).collect();

        assert!(
            inserted.contains("MyReport.docx"),
            "Should preserve the Word layout path"
        );
        assert!(
            inserted.to_lowercase().contains("word"),
            "Should set Type = Word, got: {:?}",
            inserted
        );
    }

    #[test]
    fn report_layout_conversion_not_offered_on_non_report_objects() {
        let ws = Workspace::new();

        let al_code = r#"page 50100 "My Page"
{
    RDLCLayout = 'MyPage.rdlc';
}
"#;
        let uri = Url::parse("file:///test/MyPageLayout.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 2,
                character: 4,
            },
            end: super::super::Position {
                line: 2,
                character: 4,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let layout_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.to_lowercase().contains("rendering"))
            .collect();

        assert!(
            layout_actions.is_empty(),
            "Should NOT offer rendering conversion on page objects"
        );
    }

    #[test]
    fn report_layout_conversion_not_offered_away_from_layout_property() {
        let ws = Workspace::new();

        let al_code = r#"report 50100 "My Report"
{
    RDLCLayout = 'MyReport.rdlc';

    dataset
    {
        dataitem(Customer; Customer)
        {
            column(Name; Name)
            {
            }
        }
    }
}
"#;
        let uri = Url::parse("file:///test/MyReportFar.al").unwrap();
        open_doc(&ws, &uri, al_code);

        // Cursor far from the RDLCLayout line (line 9, inside dataset)
        let range = Range {
            start: super::super::Position {
                line: 9,
                character: 12,
            },
            end: super::super::Position {
                line: 9,
                character: 12,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let layout_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.to_lowercase().contains("rendering"))
            .collect();

        assert!(
            layout_actions.is_empty(),
            "Should NOT offer conversion when cursor is far from layout property"
        );
    }

    #[test]
    fn report_layout_conversion_preserves_layout_path() {
        let ws = Workspace::new();

        let al_code = r#"report 50100 "My Report"
{
    RDLCLayout = './layouts/MyReport.rdlc';
}
"#;
        let uri = Url::parse("file:///test/MyReportPath.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 2,
                character: 4,
            },
            end: super::super::Position {
                line: 2,
                character: 4,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let layout_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.to_lowercase().contains("rendering"))
            .collect();

        assert!(!layout_actions.is_empty(), "Should offer conversion");

        let edit = layout_actions[0].edit.as_ref().unwrap();
        let (_, edits) = &edit.changes[0];
        let combined: String = edits.iter().map(|e| e.new_text.as_str()).collect();

        assert!(
            combined.contains("./layouts/MyReport.rdlc"),
            "Must not drop the layout path, got: {:?}",
            combined
        );
    }

    /// A report may already have a `rendering` section alongside one legacy
    /// property. Emitting a second block makes alc reject the file for a
    /// duplicate section.
    #[test]
    fn report_layout_conversion_merges_into_an_existing_rendering_section() {
        let al_code = r#"report 50100 "My Report"
{
    WordLayout = './layouts/Legacy.docx';

    rendering
    {
        layout(RDLCLayout)
        {
            Type = RDLC;
            LayoutFile = './layouts/Existing.rdl';
        }
    }
}
"#;
        let updated = converted(al_code, "WordLayout");

        assert_eq!(
            updated.matches("rendering").count(),
            1,
            "must not add a second rendering section:\n{updated}"
        );
        assert!(
            !updated.contains("WordLayout = "),
            "the legacy property must be removed:\n{updated}"
        );
        assert!(
            updated.contains("./layouts/Existing.rdl"),
            "the existing layout must survive:\n{updated}"
        );
        assert!(
            updated.contains("LayoutFile = './layouts/Legacy.docx';"),
            "the converted layout must land inside the section:\n{updated}"
        );
        assert_eq!(
            updated.matches("layout(RDLCLayout)").count(),
            1,
            "the generated name must not collide with the existing one:\n{updated}"
        );
    }
}
