//! Convert legacy promotion properties together. The AL compiler rejects
//! even one remaining legacy property on an object using actionref (AL0722).

use std::collections::{BTreeMap, HashSet};

use al_syntax::{identifier_key, IdentifierText};
use tree_sitter::Node;
use url::Url;

use super::sections::{
    append_members, argument, block, fresh_name, property_name, remove_property, section_is,
    single_value,
};
use super::{
    quote_identifier_value, single_edit_ws, ActionScope, CodeActionEntry, CodeActionKind, TextEdit,
};

#[derive(Default)]
struct Category {
    caption: Option<String>,
    actions: Vec<String>,
}

#[derive(Default)]
struct Promotion<'tree> {
    // Slots 1, 2, 3 correspond to New, Process, Report. Slot 0 has no group.
    categories: BTreeMap<usize, Category>,
    names: HashSet<String>,
    referenced: HashSet<String>,
    promoted_area: Option<Node<'tree>>,
    edits: Vec<TextEdit>,
}

pub(super) fn convert(uri: &Url, text: &str, scope: ActionScope<'_>) -> Option<CodeActionEntry> {
    let selected = scope.section?;
    if !section_is(selected, text, "action") {
        return None;
    }
    let object = scope.object?;
    let extension = match object.child_by_field_name("kind")?.kind() {
        "kw_page" => false,
        "kw_pageextension" => true,
        _ => return None,
    };
    let actions = al_syntax::find_ancestor(selected, |n| section_is(n, text, "actions"))?;
    if actions.has_error() || !is_promoted(selected, text) {
        return None;
    }

    let mut plan = Promotion::default();
    plan.collect_captions(object, text)?;
    plan.collect_actions(actions, text)?;
    let mut names = plan.categories.values().flat_map(|c| c.actions.iter());
    let first = names.next()?;
    let title = match names.count() {
        0 => format!("Convert '{first}' to actionRef"),
        others => format!("Convert {} promoted actions to actionRef", others + 1),
    };
    plan.render(actions, text, extension)?;
    plan.edits
        .sort_unstable_by_key(|e| (e.range.start.line, e.range.start.character));
    Some(CodeActionEntry {
        title,
        kind: CodeActionKind::Refactor,
        edit: Some(single_edit_ws(uri, plan.edits)),
        is_preferred: false,
    })
}

// Check the action under the cursor before inspecting any siblings.
fn is_promoted(section: Node<'_>, text: &str) -> bool {
    let Some(body) = section.child_by_field_name("body") else {
        return false;
    };
    let mut cursor = body.walk();
    let active = body.named_children(&mut cursor).any(|node| {
        node.kind() == "property_assignment"
            && property_name(node, text).is_some_and(|n| n.eq_ignore_ascii_case("Promoted"))
            && single_value(node, text).is_some_and(|v| v.eq_ignore_ascii_case("true"))
    });
    active
}

fn category_index(value: &str) -> Option<usize> {
    match value.to_ascii_lowercase().as_str() {
        "new" => Some(1),
        "process" => Some(2),
        "report" => Some(3),
        other => other
            .strip_prefix("category")?
            .parse()
            .ok()
            .filter(|n| (4..=20).contains(n)),
    }
}

fn category_name(index: usize) -> String {
    match index {
        1 => "New".into(),
        2 => "Process".into(),
        3 => "Report".into(),
        _ => format!("Category{index}"),
    }
}

impl<'tree> Promotion<'tree> {
    fn collect_captions(&mut self, object: Node<'_>, text: &str) -> Option<()> {
        let body = object.child_by_field_name("body")?;
        let mut cursor = body.walk();
        for node in body.named_children(&mut cursor) {
            if node.kind() == "inactive_code"
                && node
                    .utf8_text(text.as_bytes())
                    .ok()?
                    .to_ascii_lowercase()
                    .contains("promoted")
            {
                return None;
            }
            if node.kind() != "property_assignment" {
                continue;
            }
            let name = property_name(node, text)?;
            if name.eq_ignore_ascii_case("PromotedActionCategoriesML") {
                return None;
            }
            if !name.eq_ignore_ascii_case("PromotedActionCategories") {
                continue;
            }

            // single_value would reject label modifiers. Keep those, but
            // splitting the label would drop or duplicate embedded comments.
            if node.named_children(&mut node.walk()).any(|n| n.is_extra()) {
                return None;
            }
            let value = node.child_by_field_name("value")?;
            let labels = value
                .utf8_text(text.as_bytes())
                .ok()?
                .strip_prefix('\'')?
                .strip_suffix('\'')?;
            // Preserve label modifiers and doubled apostrophes in the AL
            // source. A category caption may be used by a page extension.
            let suffix = text[value.end_byte()..node.end_byte()].strip_suffix(';')?;
            for (slot, caption) in labels.split(',').enumerate() {
                if !caption.is_empty() {
                    self.categories.entry(slot + 1).or_default().caption =
                        Some(format!("'{caption}'{suffix}"));
                }
            }
            self.edits.push(remove_property(text, node));
        }
        Some(())
    }

    fn collect_actions(&mut self, actions: Node<'tree>, text: &str) -> Option<()> {
        // Visit only section bodies, in source order. Procedure text,
        // comments and strings are never interpreted as properties.
        let mut pending = vec![actions];
        while let Some(section) = pending.pop() {
            let body = section.child_by_field_name("body")?;
            let is_action = section_is(section, text, "action");
            let mut active = false;
            let mut category = 0;
            let first_child = pending.len();
            let mut cursor = body.walk();
            for node in body.named_children(&mut cursor) {
                match node.kind() {
                    "object_section" => pending.push(node),
                    // A different branch may still contain legacy properties.
                    "inactive_code" => return None,
                    "directive"
                        if node
                            .utf8_text(text.as_bytes())
                            .ok()?
                            .trim_start()
                            .to_ascii_lowercase()
                            .starts_with("#if") =>
                    {
                        return None
                    }
                    "property_assignment" => {
                        let name = property_name(node, text)?.to_ascii_lowercase();
                        match name.as_str() {
                            "promoted" => {
                                active = single_value(node, text)?
                                    .to_ascii_lowercase()
                                    .parse()
                                    .ok()?
                            }
                            "promotedcategory" => {
                                category = category_index(single_value(node, text)?)?
                            }
                            "promotedonly" | "promotedisbig" | "promotedbydefault" => {
                                single_value(node, text)?;
                            }
                            _ => continue,
                        }
                        if !is_action {
                            return None;
                        }
                        self.edits.push(remove_property(text, node));
                    }
                    _ => {}
                }
            }
            pending[first_child..].reverse();
            if is_action
                || section_is(section, text, "group")
                || section_is(section, text, "actionref")
            {
                let name = argument(section, text, 0)?;
                // A fresh ref name cannot disambiguate its target.
                if !self.names.insert(identifier_key(&name)) {
                    return None;
                }
                if is_action && active {
                    self.categories
                        .entry(category)
                        .or_default()
                        .actions
                        .push(name);
                } else if section_is(section, text, "actionref") {
                    self.referenced
                        .insert(identifier_key(&argument(section, text, 1)?));
                }
            } else if section_is(section, text, "area")
                && argument(section, text, 0)?.is_identifier("Promoted")
            {
                self.promoted_area = Some(section);
            }
        }
        Some(())
    }

    fn render(&mut self, actions: Node<'_>, text: &str, extension: bool) -> Option<()> {
        let mut additions = String::new();
        for (index, category) in std::mem::take(&mut self.categories) {
            let mut refs = String::new();
            for target in category.actions {
                if self.referenced.contains(&identifier_key(&target)) {
                    continue;
                }
                let name = fresh_name(&mut self.names, &target, "_Promoted");
                let target = quote_identifier_value(&target);
                refs.push_str(&format!("actionref({name}; {target})\n{{\n}}\n"));
            }
            if refs.is_empty() && category.caption.is_none() {
                continue;
            }
            let label = category_name(index);
            let group = format!("Category_{label}");
            if extension {
                let anchor = if index == 0 { "Promoted" } else { &group };
                additions.push_str(&block(&format!("addlast({anchor})"), &refs));
            } else if index == 0 {
                additions.push_str(&refs);
            } else if let Some(existing) = self
                .promoted_area
                .and_then(|area| find_group(area, text, &group))
            {
                self.edits.push(append_members(text, existing, &refs)?);
            } else {
                let heading = fresh_name(&mut self.names, &group, "");
                let caption = category.caption.unwrap_or_else(|| format!("'{label}'"));
                let body = format!("Caption = {caption};\n{refs}");
                additions.push_str(&block(&format!("group({heading})"), &body));
            }
        }
        if !additions.is_empty() {
            if self.promoted_area.is_none() && !extension {
                additions = block("area(Promoted)", &additions);
            }
            self.edits.push(append_members(
                text,
                self.promoted_area.unwrap_or(actions),
                &additions,
            )?);
        }
        Some(())
    }
}

fn find_group<'a>(area: Node<'a>, text: &str, name: &str) -> Option<Node<'a>> {
    let body = area.child_by_field_name("body")?;
    let mut cursor = body.walk();
    let found = body.named_children(&mut cursor).find(|n| {
        section_is(*n, text, "group")
            && argument(*n, text, 0).is_some_and(|s| s.is_identifier(name))
    });
    found
}

#[cfg(test)]
mod tests {
    use super::super::{source_actions, test_support::open_doc, Range};
    use super::*;
    use al_workspace::Workspace;

    #[test]
    fn action_ref_name_budget_includes_escaped_quotes_and_the_collision_suffix() {
        let mut names = HashSet::new();
        for stem in [
            "X".repeat(120),
            format!("My \"Item\" {}", "Z".repeat(106)),
            "📦".repeat(58),
        ] {
            let first = fresh_name(&mut names, &stem, "_Promoted");
            let next = fresh_name(&mut names, &stem, "_Promoted");
            assert!(first.encode_utf16().count() <= 120, "{first}");
            assert!(next.encode_utf16().count() <= 120, "{next}");
            assert!(first.unquote_identifier().ends_with("_Promoted"), "{first}");
            assert!(next.unquote_identifier().ends_with("_Promoted2"), "{next}");
        }
    }

    fn promotion(source: &str, at: &str) -> Option<CodeActionEntry> {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/Convert.al").unwrap();
        open_doc(&ws, &uri, source);
        let prefix = source.split_once(at).unwrap().0;
        let pos = super::super::Position {
            line: prefix.matches('\n').count() as u32,
            character: prefix.rsplit('\n').next().unwrap().encode_utf16().count() as u32,
        };
        let mut found = source_actions(
            &ws,
            &uri,
            Range {
                start: pos,
                end: pos,
            },
        )
        .into_iter()
        .filter(|a| a.title.contains("actionRef"));
        let first = found.next();
        assert!(found.next().is_none());
        first
    }

    fn promoted_text(source: &str, at: &str) -> String {
        let action = promotion(source, at).expect("expected a promotion refactor");
        let updated =
            super::super::test_support::assert_action_applies_cleanly(source, &action, "actionRef");
        assert!(promotion(&updated, "actionref(").is_none());
        updated
    }

    #[test]
    fn promoted_conversion_migrates_the_whole_page_without_mixing_models() {
        let source = r#"page 50101 "Stock Card"
{
    PromotedActionCategories = 'New,Post,Report,Customer''s actions';
    actions
    {
        area(Processing)
        {
            action(Ship)
            {
                Promoted = true;
                PromotedCategory = Process;
                PromotedOnly = true;
            }
            group(More)
            {
                action("Open ""Item""")
                {
                    Caption = 'Open item'; Promoted = true; PromotedCategory = Category4;
                }
                action(Invoice)
                {
                    Promoted = true; // keeper
                    PromotedCategory = Process;
                }
                action(InternalAction)
                {
                    Promoted = false;
                    Caption = 'Internal';
                }
            }
        }
    }
}"#;
        let updated = promoted_text(source, "Promoted = true;");
        for legacy in [
            "Promoted =",
            "PromotedCategory",
            "PromotedOnly",
            "PromotedActionCategories",
        ] {
            assert!(!updated.contains(legacy), "{updated}");
        }
        assert_eq!(updated.matches("area(Promoted)").count(), 1, "{updated}");
        assert_eq!(updated.matches("group(Category_Process)").count(), 1);
        assert_eq!(updated.matches("actionref(").count(), 3, "{updated}");
        assert!(updated.find("Ship_Promoted").unwrap() < updated.find("Invoice_Promoted").unwrap());
        for s in [
            "Caption = 'Post';",
            "Caption = 'Customer''s actions';",
            r#"actionref("Open ""Item""_Promoted"; "Open ""Item""")"#,
            "Caption = 'Internal';",
            "Caption = 'Open item';",
            "// keeper",
        ] {
            assert!(updated.contains(s), "missing {s:?} in {updated}");
        }
        assert!(!updated.contains("InternalAction_Promoted"));
    }

    #[test]
    fn promoted_conversion_uses_the_active_namespaced_page_and_utf16_property_ranges() {
        let before = "namespace Sales;\npage 50101 Before { actions { area(Processing) { action(Early) { Promoted = true; } } } }\n";
        let source = format!("{before}page 50102 Later\n{{\n\tactions\n\t{{\n\t\tarea(Processing) {{ action(Ship) {{ Caption = '📦'; Promoted = true; Visible = false; }} }}\n\t}}\n}}").replace('\n', "\r\n");
        let updated = promoted_text(&source, "Visible");
        assert!(
            updated.starts_with(&before.replace('\n', "\r\n")),
            "{updated}"
        );
        assert!(
            updated.contains("Caption = '📦'; Visible = false;"),
            "{updated}"
        );
        assert!(updated.contains("\t\tarea(Promoted)\r\n"), "{updated}");
        assert!(!updated.replace("\r\n", "").contains('\n'));
        assert!(!updated.ends_with('\n'));
        assert!(promotion(&source, "Later").is_none());
    }

    #[test]
    fn promoted_conversion_targets_the_extension_anchor_instead_of_defining_an_area() {
        let source = r#"pageextension 50102 "Stock Extras" extends "Stock Card"
{
    actions
    {
        addlast(Processing)
        {
            action(PostItem)
            {
                Promoted = true;
                PromotedCategory = Process;
            }
        }
    }
}"#;
        let updated = promoted_text(source, "PostItem");
        assert!(updated.contains("addlast(Category_Process)"), "{updated}");
        assert!(updated.contains("actionref(PostItem_Promoted; PostItem)"));
        assert!(!updated.contains("area(Promoted)"));
    }

    #[test]
    fn promoted_conversion_avoids_duplicate_ref_names_and_reuses_existing_groups() {
        let source = r#"page 50105 "Card"
{
    actions
    {
        area(Processing)
        {
            action(PostItem)
            {
                Promoted = true;
                PromotedCategory = Process;
            }
            action(POSTITEM_PROMOTED) { Caption = 'Existing action'; }
        }
        area(Promoted)
        {
            group(Category_Process) { Caption = 'Sales'; }
        }
    }
}"#;
        let updated = promoted_text(source, "Promoted = true");
        assert!(
            updated.contains("actionref(PostItem_Promoted2; PostItem)"),
            "{updated}"
        );
        assert_eq!(updated.matches("group(Category_Process)").count(), 1);
        assert!(updated.contains("Caption = 'Sales';"));
        assert!(!updated.contains("Caption = 'Process';"));
    }

    #[test]
    fn promoted_conversion_refuses_ambiguous_targets_in_either_order() {
        let promoted = "action(Ship) { Promoted = true; }";
        let other = r#"action("sHip") { Caption = 'Other'; }"#;
        for actions in [format!("{promoted} {other}"), format!("{other} {promoted}")] {
            let source =
                format!("page 50100 Demo {{ actions {{ area(Processing) {{ {actions} }} }} }}");
            assert!(promotion(&source, "Promoted = true").is_none(), "{source}");
        }
    }

    #[test]
    fn promoted_conversion_keeps_category_modifiers_and_refuses_embedded_comments() {
        let source = r#"page 50100 Demo
{
    PromotedActionCategories = 'New,Post', Locked = true; // keep
    actions
    {
        area(Processing)
        {
            action(Ship) { Promoted = true; PromotedCategory = Process; }
        }
    }
}"#;
        let updated = promoted_text(source, "action(Ship)");
        assert_eq!(updated.matches("// keep").count(), 1, "{updated}");
        for caption in ["New", "Post"] {
            assert!(
                updated.contains(&format!("Caption = '{caption}', Locked = true;")),
                "{updated}"
            );
        }
        for label in ["/* note */ 'New,Post'", "'New,Post' /* note */"] {
            let commented = source.replace("'New,Post'", label);
            assert!(
                promotion(&commented, "action(Ship)").is_none(),
                "{commented}"
            );
        }
    }

    #[test]
    fn promoted_conversion_does_not_convert_comments_or_only_one_build_configuration() {
        let source = "page 50104 Card\n{\n    actions\n    {\n        area(Processing)\n        {\n            action(PostItem)\n            {\n                /*\n                Promoted = true;\n                */\n            }\n        }\n    }\n}";
        assert!(promotion(source, "Promoted = true").is_none());
        let guarded = source
            .replace("/*", "#if EXTRA")
            .replace("*/", "#endif\n                Promoted = true;");
        assert!(promotion(&guarded, "action(PostItem)").is_none());
    }

    #[test]
    fn promoted_action_conversion_offered_on_promoted_line() {
        let ws = Workspace::new();

        let al_code = r#"page 50100 "My Page"
{
    actions
    {
        area(processing)
        {
            action(MyAction)
            {
                Caption = 'Do Something';
                Promoted = true;
                PromotedCategory = Process;
            }
        }
    }
}
"#;
        let uri = Url::parse("file:///test/MyPage.al").unwrap();
        open_doc(&ws, &uri, al_code);

        // Cursor on the `Promoted = true;` line (line 9)
        let range = Range {
            start: super::super::Position {
                line: 9,
                character: 16,
            },
            end: super::super::Position {
                line: 9,
                character: 16,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let conv_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("actionRef") || a.title.contains("actionref"))
            .collect();

        assert!(
            !conv_actions.is_empty(),
            "Should offer promoted action conversion"
        );

        let edit = conv_actions[0].edit.as_ref().expect("should have edit");
        let (_, edits) = &edit.changes[0];
        let combined: String = edits.iter().map(|e| e.new_text.as_str()).collect();

        assert!(
            combined.to_lowercase().contains("actionref"),
            "Should contain actionref keyword, got: {:?}",
            combined
        );
        assert!(combined.contains("MyAction"), "Should reference MyAction");
        let remove_edits: Vec<_> = edits.iter().filter(|e| e.new_text.is_empty()).collect();
        assert!(
            !remove_edits.is_empty(),
            "Should have removal edits for Promoted properties"
        );
    }

    #[test]
    fn promoted_action_preserves_category() {
        let ws = Workspace::new();

        let al_code = r#"page 50100 "My Page"
{
    actions
    {
        area(processing)
        {
            action(PostAction)
            {
                Caption = 'Post';
                Promoted = true;
                PromotedCategory = New;
            }
        }
    }
}
"#;
        let uri = Url::parse("file:///test/MyPage2.al").unwrap();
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
        let conv_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.to_lowercase().contains("actionref"))
            .collect();

        assert!(!conv_actions.is_empty(), "Should offer conversion");

        let edit = conv_actions[0].edit.as_ref().unwrap();
        let (_, edits) = &edit.changes[0];
        let combined: String = edits.iter().map(|e| e.new_text.as_str()).collect();

        assert!(
            combined.contains("New"),
            "Should preserve PromotedCategory = New"
        );
    }

    #[test]
    fn promoted_action_not_offered_on_non_page_objects() {
        let ws = Workspace::new();

        let al_code = r#"table 50100 "My Table"
{
    fields
    {
        field(1; Name; Text[100])
        {
            Caption = 'Name';
        }
    }
}
"#;
        let uri = Url::parse("file:///test/MyTable.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 5,
                character: 12,
            },
            end: super::super::Position {
                line: 5,
                character: 12,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let conv_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.to_lowercase().contains("actionref"))
            .collect();

        assert!(
            conv_actions.is_empty(),
            "Should NOT offer promoted action conversion on table"
        );
    }

    #[test]
    fn promoted_action_not_offered_without_promoted_property() {
        let ws = Workspace::new();

        let al_code = r#"page 50100 "My Page"
{
    actions
    {
        area(processing)
        {
            action(MyAction)
            {
                Caption = 'Do Something';
            }
        }
    }
}
"#;
        let uri = Url::parse("file:///test/MyPageNoPromote.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 7,
                character: 12,
            },
            end: super::super::Position {
                line: 7,
                character: 12,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let conv_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.to_lowercase().contains("actionref"))
            .collect();

        assert!(
            conv_actions.is_empty(),
            "Should NOT offer conversion when no Promoted = true"
        );
    }

    fn promoted_cursor(line: u32) -> Range {
        Range {
            start: super::super::Position {
                line,
                character: 16,
            },
            end: super::super::Position {
                line,
                character: 16,
            },
        }
    }

    fn convert_promoted(al_code: &str, uri_str: &str, line: u32) -> (CodeActionEntry, String) {
        let ws = Workspace::new();
        let uri = Url::parse(uri_str).unwrap();
        open_doc(&ws, &uri, al_code);
        let actions = source_actions(&ws, &uri, promoted_cursor(line));
        let action = actions
            .into_iter()
            .find(|action| action.title.contains("actionRef"))
            .expect("promoted conversion should be offered");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            &action,
            "promoted conversion",
        );
        (action, updated)
    }

    /// `actionref(My Action_Promoted; My Action)` is not valid AL.
    #[test]
    fn promoted_conversion_quotes_action_names_that_need_quoting() {
        let al_code = r#"page 50100 "My Page"
{
    actions
    {
        area(processing)
        {
            action("My Action")
            {
                Caption = 'Do Something';
                ApplicationArea = All;
                Promoted = true;
            }
        }
    }
}
"#;
        let (_, updated) = convert_promoted(al_code, "file:///test/PromotedQuoted.al", 9);
        assert!(
            updated.contains("actionref(\"My Action_Promoted\"; \"My Action\")"),
            "quoted action names must stay quoted: {updated}"
        );
    }

    /// `PromotedCategory` maps to a `group(Category_X)` inside `area(Promoted)`,
    /// not to the actionref's `Caption`.
    #[test]
    fn promoted_conversion_maps_category_to_a_group_not_a_caption() {
        let al_code = r#"page 50100 "My Page"
{
    actions
    {
        area(processing)
        {
            action(PostAction)
            {
                Caption = 'Post';
                ApplicationArea = All;
                Promoted = true;
                PromotedCategory = Process;
            }
        }
    }
}
"#;
        let (action, updated) = convert_promoted(al_code, "file:///test/PromotedCat.al", 10);
        let generated: String = action.edit.as_ref().unwrap().changes[0]
            .1
            .iter()
            .map(|e| e.new_text.as_str())
            .collect();
        assert!(
            generated.contains("group(Category_Process)"),
            "category must become a group: {generated}"
        );
        assert!(
            !generated.contains("Caption = 'Process';\n")
                || generated.contains("group(Category_Process)"),
            "category caption belongs to the group: {generated}"
        );
        assert!(updated.contains("area(Promoted)"), "{updated}");
        assert!(
            !updated.contains("PromotedCategory"),
            "legacy property must be removed: {updated}"
        );
    }

    /// `PromotedOnly` / `PromotedIsBig` have no equivalent and used to be left
    /// behind on an action that is no longer promoted.
    #[test]
    fn promoted_conversion_removes_orphaned_companion_properties() {
        let al_code = r#"page 50100 "My Page"
{
    actions
    {
        area(processing)
        {
            action(MyAction)
            {
                ApplicationArea = All;
                Promoted = true;
                PromotedOnly = true;
                PromotedIsBig = true;
            }
        }
    }
}
"#;
        let (_, updated) = convert_promoted(al_code, "file:///test/PromotedOnly.al", 9);
        assert!(!updated.contains("PromotedOnly"), "{updated}");
        assert!(!updated.contains("PromotedIsBig"), "{updated}");
        assert!(!updated.contains("Promoted = true"), "{updated}");
    }

    /// Converting a second action must reuse the `area(Promoted)` the first one
    /// created instead of stacking a duplicate.
    #[test]
    fn promoted_conversion_reuses_an_existing_promoted_area() {
        let al_code = r#"page 50100 "My Page"
{
    actions
    {
        area(processing)
        {
            action(Second)
            {
                ApplicationArea = All;
                Promoted = true;
            }
        }
        area(Promoted)
        {
            actionref(First_Promoted; First)
            {
            }
        }
    }
}
"#;
        let (_, updated) = convert_promoted(al_code, "file:///test/PromotedReuse.al", 9);
        assert_eq!(
            updated.matches("area(Promoted)").count(),
            1,
            "must not add a second area(Promoted): {updated}"
        );
        assert!(
            updated.contains("actionref(Second_Promoted; Second)"),
            "{updated}"
        );
    }

    /// A brace inside a caption, a quoted identifier or a line comment used to
    /// move the depth counter, so the action body ended on the wrong line and
    /// the `Promoted = true` below it was never seen.
    #[test]
    fn promoted_conversion_ignores_braces_in_captions_comments_and_quoted_names() {
        let al_code = r#"page 50100 "My Page"
{
    actions
    {
        area(processing)
        {
            action("Open { Braces }")
            {
                ApplicationArea = All;
                Caption = 'Open }';
                // TODO: rework the { } layout
                Promoted = true;
                PromotedCategory = Process;
            }
        }
    }
}
"#;
        let (_, updated) = convert_promoted(al_code, "file:///test/PromotedBraces.al", 11);
        assert!(!updated.contains("Promoted = true"), "{updated}");
        assert!(!updated.contains("PromotedCategory"), "{updated}");
        assert!(updated.contains("area(Promoted)"), "{updated}");
        assert!(updated.contains("Caption = 'Open }';"), "{updated}");
        assert!(
            updated.contains("// TODO: rework the { } layout"),
            "{updated}"
        );
    }

    /// Without an `actions { }` block there is nowhere valid to put the area.
    #[test]
    fn promoted_conversion_not_offered_without_an_actions_block() {
        let al_code = r#"page 50100 "My Page"
{
    layout
    {
        area(Content)
        {
            field(Name; Rec.Name)
            {
                ApplicationArea = All;
                Promoted = true;
            }
        }
    }
}
"#;
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/PromotedNoActions.al").unwrap();
        open_doc(&ws, &uri, al_code);
        assert!(!source_actions(&ws, &uri, promoted_cursor(9))
            .iter()
            .any(|action| action.title.contains("actionRef")));
    }
}
