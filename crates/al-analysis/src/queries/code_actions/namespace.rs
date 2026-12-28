//! Namespace and using-directive code actions.

use al_syntax::lint::mask_non_code_keep_quoted_identifiers;
use al_syntax::IdentifierText;
use url::Url;

use super::single_edit_ws;
use super::{CodeActionEntry, CodeActionKind, Range, TextEdit};
use al_workspace::Workspace;

/// Extract the unresolved type name from an AL diagnostic message.
///
/// Handles formats produced by the Microsoft AL compiler:
/// - `"Type 'Foo' could not be found"`
/// - `"The type 'Foo' could not be found"`
/// - `"'Foo' does not exist in the current context"`
/// - `"Foo could not be found"` (no quotes)
pub(super) fn extract_type_name_from_diagnostic(message: &str) -> Option<String> {
    if let Some(start) = message.find('\'') {
        let rest = &message[start + 1..];
        if let Some(end) = rest.find('\'') {
            let name = &rest[..end];
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }

    // Fallback: "TypeName could not be found" — take the first word
    if message.contains("could not be found") {
        let word = message.split_whitespace().next()?;
        let word = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
        if !word.is_empty() {
            return Some(word.to_string());
        }
    }

    None
}

pub(super) fn source_action_add_using(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    range: Range,
) -> Vec<CodeActionEntry> {
    add_using_actions(workspace, uri, text, range, None)
}

pub(super) fn add_using_actions(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    range: Range,
    diagnostic_name: Option<&str>,
) -> Vec<CodeActionEntry> {
    let word = extract_word_at_position(text, range);
    // Some compiler messages have no source span. Keep the message-based
    // fallback, but don't act on a stale diagnostic over masked text.
    if word.is_empty() && (diagnostic_name.is_none() || range != Range::default()) {
        return Vec::new();
    }
    let matches = workspace
        .symbols
        .get_by_name(diagnostic_name.unwrap_or(&word));
    if matches.is_empty() {
        return Vec::new();
    }

    let header = using_header(text);
    if header.unsafe_location {
        return Vec::new();
    }
    let mut namespaces: Vec<_> = matches
        .iter()
        .map(|e| e.namespace.as_str())
        .filter(|ns| !ns.is_empty() && !header.in_scope(ns))
        .collect();
    namespaces.sort_unstable_by_key(|ns| (ns.identifier_key(), *ns));
    namespaces.dedup_by(|a, b| a.is_identifier(b));

    let preferred = diagnostic_name.is_some() && namespaces.len() == 1;
    let eol = super::doc_region::line_ending(text);
    let prefix = if header.inline { eol } else { "" };
    let at = header.at;
    namespaces
        .into_iter()
        .map(|ns| {
            let edit = TextEdit {
                range: Range { start: at, end: at },
                new_text: format!("{prefix}using {ns};{eol}"),
            };
            CodeActionEntry {
                title: format!("Add using {ns}"),
                kind: CodeActionKind::QuickFix,
                edit: Some(single_edit_ws(uri, vec![edit])),
                is_preferred: preferred,
            }
        })
        .collect()
}

/// The syntax mask preserves bytes, not UTF-16 columns. Translate against
/// the original line before looking up the identifier in the masked one.
fn extract_word_at_position(text: &str, range: Range) -> String {
    if range.start.line != range.end.line || range.start.character > range.end.character {
        return String::new();
    }
    let mut in_block = false;
    for (row, line) in text.lines().enumerate() {
        if row != range.start.line as usize && !in_block && !line.contains("/*") {
            continue;
        }
        let (code, next) = mask_non_code_keep_quoted_identifiers(line, in_block);
        in_block = next;
        if row != range.start.line as usize {
            continue;
        }
        let start = al_syntax::utf16_col_to_byte_offset(line, range.start.character as usize);
        let end = al_syntax::utf16_col_to_byte_offset(line, range.end.character as usize);
        if start >= line.len()
            || al_syntax::byte_col_to_utf16_col(line, start) != range.start.character
            || al_syntax::byte_col_to_utf16_col(line, end) != range.end.character
        {
            return String::new();
        }
        let Some(token) = al_syntax::context::completion_identifier(&code, start) else {
            return String::new();
        };
        if token.needs_closing_quote || !token.range.contains(&start) || end > token.range.end {
            return String::new();
        }
        return code[token.range].unquote_identifier().into_owned();
    }
    String::new()
}

#[derive(Default)]
struct UsingHeader {
    namespace: Option<String>,
    usings: Vec<String>,
    at: super::Position,
    inline: bool,
    unsafe_location: bool,
}

impl UsingHeader {
    fn in_scope(&self, name: &str) -> bool {
        self.namespace
            .iter()
            .chain(&self.usings)
            .any(|ns| ns.is_identifier(name))
    }
}

#[cfg(test)]
fn parse_using_directives(text: &str) -> (Vec<String>, u32) {
    let header = using_header(text);
    (header.usings, header.at.line)
}

fn using_header(text: &str) -> UsingHeader {
    let mut header = UsingHeader::default();
    header.at.character = u32::from(text.starts_with('\u{feff}'));
    // The syntax mask works one line at a time. Keep a directive open
    // across comments and newlines until its terminating semicolon.
    let mut pending = None;
    let mut name = String::new();
    let mut depth = 0usize;
    let mut in_block = false;
    for (row, raw) in text.split_inclusive('\n').enumerate() {
        let line = raw.trim_end_matches(['\r', '\n']);
        let (code, next) = mask_non_code_keep_quoted_identifiers(line, in_block);
        in_block = next;
        let mut rest = code.trim_start_matches('\u{feff}').trim_start();
        if let Some(directive) = rest.strip_prefix('#') {
            if pending.is_some() {
                header.unsafe_location = true;
                return header;
            }
            let word = directive
                .trim_start()
                .split(|c: char| !c.is_ascii_alphabetic())
                .next()
                .unwrap_or_default();
            if word.eq_ignore_ascii_case("if") {
                depth += 1;
            } else if word.eq_ignore_ascii_case("endif") {
                depth = depth.saturating_sub(1);
            }
            continue;
        }
        while !rest.is_empty() {
            if pending.is_none() {
                let (keyword, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
                let is_namespace = keyword.eq_ignore_ascii_case("namespace");
                if !is_namespace && !keyword.eq_ignore_ascii_case("using") {
                    // A sibling branch may still declare its own namespace.
                    header.unsafe_location = depth != 0;
                    return header;
                }
                if is_namespace && depth != 0 {
                    // There may be no common point after the namespace.
                    header.unsafe_location = true;
                    return header;
                }
                pending = Some(is_namespace);
                rest = tail;
            }
            let Some((part, after)) = rest.split_once(';') else {
                name.push_str(rest.trim());
                break;
            };
            name.push_str(part.trim());
            let path = name.split('.').map(str::trim).collect::<Vec<_>>().join(".");
            name.clear();
            if pending.take() == Some(true) {
                header.namespace = Some(path);
            } else {
                header.usings.push(path);
            }
            rest = after.trim_start();
            // A conditional import can conflict with a new one, but it
            // cannot anchor an unconditional edit.
            if depth != 0 {
                continue;
            }
            // Never insert inside a trailing block comment, beyond EOF,
            // or after an object sharing the directive's physical line.
            header.inline = in_block || !rest.is_empty() || !raw.ends_with('\n');
            header.at = if header.inline {
                super::Position {
                    line: row as u32,
                    character: al_syntax::byte_col_to_utf16_col(line, code.len() - after.len()),
                }
            } else {
                super::Position {
                    line: row as u32 + 1,
                    character: 0,
                }
            };
        }
    }
    header
}

#[cfg(test)]
mod tests {
    use super::super::{namespace_quick_fix_for_diagnostic, source_actions, DiagnosticInfo};
    use super::*;
    use al_symbols::{ObjectKind, SymbolEntry};
    use al_workspace::Workspace;
    use url::Url;

    fn open_doc(ws: &Workspace, uri: &Url, al_code: &str) {
        ws.documents.open(uri.clone(), al_code.to_string()).unwrap();
    }

    fn make_entry_with_namespace(kind: ObjectKind, id: i32, name: &str, ns: &str) -> SymbolEntry {
        SymbolEntry {
            kind,
            id,
            name: name.to_string(),
            package: "TestPkg".to_string(),
            namespace: ns.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn add_using_offered_for_unresolved_type_in_known_namespace() {
        let ws = Workspace::new();

        ws.symbols.add_entries(&[make_entry_with_namespace(
            ObjectKind::Table,
            18,
            "Customer",
            "Microsoft.Sales",
        )]);

        // AL file that uses Customer but doesn't have the right `using`
        let al_code = r#"namespace MyCompany.MyApp;

codeunit 50100 "My Codeunit"
{
    var
        Cust: Record Customer;
}
"#;
        let uri = Url::parse("file:///test/MyCU.al").unwrap();
        open_doc(&ws, &uri, al_code);

        // Cursor on line 5: "        Cust: Record Customer;"
        // "Customer" starts at col 21, ends at col 29
        let range = Range {
            start: super::super::Position {
                line: 5,
                character: 21,
            },
            end: super::super::Position {
                line: 5,
                character: 29,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let using_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("using"))
            .collect();

        assert!(!using_actions.is_empty(), "Should offer 'Add using' action");
        assert!(using_actions[0].title.contains("Microsoft.Sales"));

        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            using_actions[0],
            "add using",
        );
        assert!(
            updated.contains("using Microsoft.Sales;"),
            "the directive must land in the file: {updated}"
        );
    }

    #[test]
    fn add_using_not_offered_when_namespace_already_imported() {
        let ws = Workspace::new();

        ws.symbols.add_entries(&[make_entry_with_namespace(
            ObjectKind::Table,
            18,
            "Customer",
            "Microsoft.Sales",
        )]);

        // File already has `using Microsoft.Sales;`
        let al_code = r#"namespace MyCompany.MyApp;
using Microsoft.Sales;

codeunit 50100 "My Codeunit"
{
    var
        Cust: Record Customer;
}
"#;
        let uri = Url::parse("file:///test/MyCU.al").unwrap();
        open_doc(&ws, &uri, al_code);

        // Line 6: "        Cust: Record Customer;" — Customer at col 21-29
        let range = Range {
            start: super::super::Position {
                line: 6,
                character: 21,
            },
            end: super::super::Position {
                line: 6,
                character: 29,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let using_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("using"))
            .collect();

        assert!(
            using_actions.is_empty(),
            "Should NOT offer 'Add using' when already imported"
        );
    }

    #[test]
    fn add_using_not_offered_when_no_matching_symbol() {
        let ws = Workspace::new();

        let al_code = r#"namespace MyCompany.MyApp;

codeunit 50100 "My Codeunit"
{
    var
        Cust: Record NonExistentTable;
}
"#;
        let uri = Url::parse("file:///test/MyCU.al").unwrap();
        open_doc(&ws, &uri, al_code);

        // "NonExistentTable" at col 21-37
        let range = Range {
            start: super::super::Position {
                line: 5,
                character: 21,
            },
            end: super::super::Position {
                line: 5,
                character: 37,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let using_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("using"))
            .collect();

        assert!(
            using_actions.is_empty(),
            "Should NOT offer 'Add using' for unknown types"
        );
    }

    #[test]
    fn add_using_offers_multiple_namespaces() {
        let ws = Workspace::new();

        ws.symbols.add_entries(&[
            make_entry_with_namespace(ObjectKind::Table, 18, "Customer", "Microsoft.Sales"),
            make_entry_with_namespace(ObjectKind::Table, 50100, "Customer", "MyCompany.CRM"),
        ]);

        let al_code = r#"namespace MyCompany.MyApp;

codeunit 50100 "My Codeunit"
{
    var
        Cust: Record Customer;
}
"#;
        let uri = Url::parse("file:///test/MyCU.al").unwrap();
        open_doc(&ws, &uri, al_code);

        // "Customer" at col 21-29
        let range = Range {
            start: super::super::Position {
                line: 5,
                character: 21,
            },
            end: super::super::Position {
                line: 5,
                character: 29,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let using_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("using"))
            .collect();

        assert_eq!(
            using_actions.len(),
            2,
            "Should offer one action per namespace"
        );
    }

    #[test]
    fn conditional_imports_do_not_anchor_unconditional_edits() {
        let header = using_header("namespace Demo;\n#if DEBUG\nusing Other;\n#if TEST\nusing A;\n#endif\n#else\nusing B;\n#endif\ncodeunit 1 Test {}");
        assert_eq!(header.at.line, 1);
        assert!(!header.unsafe_location);
        assert!(header.in_scope("Other"));
        assert!(header.in_scope("B"));
        let body =
            using_header("namespace Demo;\ncodeunit 1 Test {\n#if DEBUG\nusing Fake;\n#endif\n}");
        assert_eq!(body.at.line, 1);
        assert!(!body.unsafe_location);
        assert!(!body.in_scope("Fake"));
        assert!(using_header("#if DEBUG\nnamespace A;\n#endif\n").unsafe_location);
    }

    #[test]
    fn an_object_in_one_branch_can_hide_a_namespace_in_another() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/Branches.al").unwrap();
        ws.symbols.add_entries(&[make_entry_with_namespace(
            ObjectKind::Table,
            18,
            "Customer",
            "Microsoft.Sales",
        )]);
        let plain = "namespace Demo;\ncodeunit 50100 App { var Cust: Record Customer; }\n";
        let mixed = format!("#if LEGACY\ncodeunit 50100 LegacyApp {{}}\n#else\n{plain}#endif\n");
        let actions = |text: &str, line, diagnostic| {
            let range = Range {
                start: super::super::Position {
                    line,
                    character: 38,
                },
                end: super::super::Position {
                    line,
                    character: 46,
                },
            };
            if diagnostic {
                add_using_actions(&ws, &uri, text, range, Some("Customer"))
            } else {
                source_action_add_using(&ws, &uri, text, range)
            }
        };
        for diagnostic in [false, true] {
            assert!(actions(&mixed, 4, diagnostic).is_empty());
            let valid = actions(plain, 1, diagnostic);
            assert_eq!(valid.len(), 1);
            assert_eq!(valid[0].title, "Add using Microsoft.Sales");
            assert_eq!(
                valid[0].edit.as_ref().unwrap().changes[0].1[0]
                    .range
                    .start
                    .line,
                1
            );
        }
    }

    #[test]
    fn multiline_directives_end_at_the_real_semicolon() {
        let header = using_header("namespace\r\n Demo;\r\nusing /* ; */\r\n One. /*\r\n #if DEBUG\r\n */ Stock\r\n ; // done\r\ncodeunit 1 Test {}");
        assert!(header.in_scope("Demo"));
        assert!(header.in_scope("One.Stock"));
        assert_eq!(header.at.line, 7);
        assert!(!header.inline);
        let header = using_header("using Microsoft.Sales\n;\ncodeunit 1 Test {}");
        assert!(header.in_scope("Microsoft.Sales"));
        assert_eq!(header.at.line, 2);
    }

    #[test]
    fn commented_imports_and_current_namespace_are_already_in_scope() {
        let text = "\u{feff}namespace Here;\r\n/*\r\nusing Fake;\r\n*/\r\nuSiNg\tOne.Stock; // keep\r\nusing Two /* note */ . Stock; /* keep */\r\ncodeunit 1 Test {}";
        let header = using_header(text);
        assert!(header.in_scope("here"));
        assert!(header.in_scope("ONE.Stock"));
        assert!(header.in_scope("Two.Stock"));
        assert!(!header.in_scope("Fake"));
        assert_eq!(
            header.at,
            super::super::Position {
                line: 6,
                character: 0
            }
        );
    }

    #[test]
    fn quoted_utf16_reference_ignores_multiline_comments_and_escaped_strings() {
        let text = "/*\nCustomer\n*/ Message('It''s \"Customer\"'); /* 😀 */ C: Record \"A \"\"Blue\"\" Box\";";
        let cursor = |line, character| {
            let at = super::super::Position { line, character };
            extract_word_at_position(text, Range { start: at, end: at })
        };
        assert_eq!(cursor(1, 3), "");
        assert_eq!(cursor(2, 21), "");
        let line = text.lines().nth(2).unwrap();
        let col = line[..line.find("Blue").unwrap()].encode_utf16().count() as u32;
        assert_eq!(cursor(2, col), "A \"Blue\" Box");
    }

    #[test]
    fn add_using_preserves_bom_crlf_and_does_not_repeat_after_application() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/Using.al").unwrap();
        ws.symbols.add_entries(&[
            make_entry_with_namespace(ObjectKind::Table, 1, "Blue Box", "One.Stock"),
            make_entry_with_namespace(ObjectKind::Table, 2, "Blue Box", "Two.Stock"),
        ]);
        let body = "codeunit 50100 Demo { var \"😀\": Record \"Blue Box\"; }\r\n";
        for (prefix, expected) in [
            ("\u{feff}", "\u{feff}using One.Stock;\r\n"),
            (
                "\u{feff}namespace Demo;\r\n",
                "\u{feff}namespace Demo;\r\nusing One.Stock;\r\n",
            ),
            (
                "namespace Demo; /*\r\n fake */\r\n",
                "namespace Demo;\r\nusing One.Stock;\r\n /*\r\n fake */\r\n",
            ),
        ] {
            let source = format!("{prefix}{body}");
            let range = |text: &str| {
                let (before, _) = text.split_once("\"Blue Box\"").unwrap();
                let line = before.matches('\n').count() as u32;
                let character = before.rsplit('\n').next().unwrap().encode_utf16().count() as u32;
                Range {
                    start: super::super::Position { line, character },
                    end: super::super::Position {
                        line,
                        character: character + 10,
                    },
                }
            };
            let span = range(&source);
            let actions = source_action_add_using(&ws, &uri, &source, span);
            assert_eq!(actions.len(), 2);
            assert_eq!(actions[0].title, "Add using One.Stock");
            assert_eq!(actions[1].title, "Add using Two.Stock");
            let edits = &actions[0].edit.as_ref().unwrap().changes[0].1;
            let updated = super::super::test_support::apply_text_edits(&source, edits);
            assert_eq!(updated, format!("{expected}{body}"));
            let again = add_using_actions(&ws, &uri, &updated, range(&updated), Some("Blue Box"));
            assert_eq!(again.len(), 1);
            assert_eq!(again[0].title, "Add using Two.Stock");
            assert!(again[0].is_preferred);
        }
    }

    #[test]
    fn insertion_point_after_existing_using_directives() {
        let source =
            "namespace MyApp;\nusing Foo.Bar;\nusing Baz.Qux;\n\ncodeunit 50100 Test { }\n";
        let (usings, insert_line) = parse_using_directives(source);
        assert_eq!(usings, vec!["Foo.Bar", "Baz.Qux"]);
        // Should insert after line 2 (0-indexed), i.e. insert_line == 3
        assert_eq!(insert_line, 3, "should insert after last using line");
    }

    #[test]
    fn insertion_point_after_namespace_when_no_usings() {
        let source = "namespace MyApp;\n\ncodeunit 50100 Test { }\n";
        let (usings, insert_line) = parse_using_directives(source);
        assert!(usings.is_empty());
        // Namespace line is 0, so insert after it at line 1
        assert_eq!(insert_line, 1, "should insert after namespace line");
    }

    #[test]
    fn insertion_point_at_top_when_no_header() {
        let source = "codeunit 50100 Test { }\n";
        let (usings, insert_line) = parse_using_directives(source);
        assert!(usings.is_empty());
        assert_eq!(insert_line, 0, "should insert at top when no header");
    }

    #[test]
    fn extract_type_name_from_quoted_al0185_message() {
        assert_eq!(
            extract_type_name_from_diagnostic("Type 'SalesHeader' could not be found"),
            Some("SalesHeader".to_string()),
        );
    }

    #[test]
    fn extract_type_name_from_unquoted_message() {
        assert_eq!(
            extract_type_name_from_diagnostic("MyTable could not be found"),
            Some("MyTable".to_string()),
        );
    }

    #[test]
    fn extract_type_name_from_does_not_exist_message() {
        assert_eq!(
            extract_type_name_from_diagnostic(
                "'PostingGroup' does not exist in the current context"
            ),
            Some("PostingGroup".to_string()),
        );
    }

    #[test]
    fn diagnostic_quick_fix_offered_for_al0185() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[make_entry_with_namespace(
            ObjectKind::Table,
            18,
            "Customer",
            "Microsoft.Sales",
        )]);

        let al_code = "namespace MyApp;\n\ncodeunit 50100 Test { var c: Record Customer; }\n";
        let uri = Url::parse("file:///test/T.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let diag = DiagnosticInfo {
            range: Range::default(),
            message: "Type 'Customer' could not be found".to_string(),
            code: Some("AL0185".to_string()),
        };

        let actions = namespace_quick_fix_for_diagnostic(&ws, &uri, al_code, &diag);
        assert_eq!(actions.len(), 1);
        assert!(actions[0].title.contains("Microsoft.Sales"));
        assert!(actions[0].is_preferred, "single match should be preferred");

        let edit = actions[0].edit.as_ref().unwrap();
        let (_, edits) = &edit.changes[0];
        assert!(edits[0].new_text.contains("using Microsoft.Sales;"));
        assert_eq!(edits[0].range.start.line, 1);
    }

    #[test]
    fn diagnostic_quick_fix_not_preferred_when_multiple_namespaces() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[
            make_entry_with_namespace(ObjectKind::Table, 18, "Customer", "Microsoft.Sales"),
            make_entry_with_namespace(ObjectKind::Table, 50100, "Customer", "MyCompany.CRM"),
        ]);

        let al_code = "namespace MyApp;\n\ncodeunit 50100 Test { }\n";
        let uri = Url::parse("file:///test/T.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let diag = DiagnosticInfo {
            range: Range::default(),
            message: "Type 'Customer' could not be found".to_string(),
            code: Some("AL0185".to_string()),
        };

        let actions = namespace_quick_fix_for_diagnostic(&ws, &uri, al_code, &diag);
        assert_eq!(actions.len(), 2);
        for a in &actions {
            assert!(
                !a.is_preferred,
                "should not be preferred when multiple options"
            );
        }
    }

    #[test]
    fn diagnostic_quick_fix_skipped_when_already_imported() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[make_entry_with_namespace(
            ObjectKind::Table,
            18,
            "Customer",
            "Microsoft.Sales",
        )]);

        let al_code = "namespace MyApp;\nusing Microsoft.Sales;\n\ncodeunit 50100 Test { }\n";
        let uri = Url::parse("file:///test/T.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let diag = DiagnosticInfo {
            range: Range::default(),
            message: "Type 'Customer' could not be found".to_string(),
            code: Some("AL0185".to_string()),
        };

        let actions = namespace_quick_fix_for_diagnostic(&ws, &uri, al_code, &diag);
        assert!(
            actions.is_empty(),
            "should not offer when namespace already imported"
        );
    }

    #[test]
    fn diagnostic_quick_fix_ignored_for_unrelated_diagnostic() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[make_entry_with_namespace(
            ObjectKind::Table,
            18,
            "Customer",
            "Microsoft.Sales",
        )]);

        let al_code = "namespace MyApp;\n\ncodeunit 50100 Test { }\n";
        let uri = Url::parse("file:///test/T.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let diag = DiagnosticInfo {
            range: Range::default(),
            message: "Some other compile error".to_string(),
            code: Some("AL-L001".to_string()),
        };

        let actions = namespace_quick_fix_for_diagnostic(&ws, &uri, al_code, &diag);
        assert!(
            actions.is_empty(),
            "should return nothing for unrelated diagnostics"
        );
    }

    #[test]
    fn diagnostic_quick_fix_works_via_message_without_code() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[make_entry_with_namespace(
            ObjectKind::Codeunit,
            50100,
            "PostingSetup",
            "MyNs.Finance",
        )]);

        let al_code = "namespace MyApp;\n\ncodeunit 50200 Test { }\n";
        let uri = Url::parse("file:///test/T.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let diag = DiagnosticInfo {
            range: Range::default(),
            message: "Type 'PostingSetup' could not be found".to_string(),
            code: None, // no code — message-based detection
        };

        let actions = namespace_quick_fix_for_diagnostic(&ws, &uri, al_code, &diag);
        assert_eq!(actions.len(), 1);
        assert!(actions[0].title.contains("MyNs.Finance"));
    }

    // Bug: extract_word_at_position closing quote
    // When cursor is on a closing `"` of a quoted identifier, the word
    // extracted should be the full inner name, not empty.
    #[test]
    fn extract_word_at_cursor_on_closing_quote_returns_inner_name() {
        // Line: `        SH: Record "Sales Header";`
        // Positions (0-based):
        //   `"` open  at col 19
        //   `S` at col 20
        //   `r` at col 31
        //   `"` close at col 32
        let text = "        SH: Record \"Sales Header\";\n";
        let range = Range {
            start: super::super::Position {
                line: 0,
                character: 32,
            },
            end: super::super::Position {
                line: 0,
                character: 32,
            },
        };

        let word = extract_word_at_position(text, range);
        assert_eq!(
            word, "Sales Header",
            "Should extract 'Sales Header' when cursor is on closing quote"
        );
    }

    fn cursor_word(text: &str, character: u32) -> String {
        extract_word_at_position(
            text,
            Range {
                start: super::super::Position { line: 0, character },
                end: super::super::Position { line: 0, character },
            },
        )
    }

    /// A cursor *between* two quoted identifiers used to pair the closing quote
    /// of the first with the opening quote of the second, yielding garbage.
    #[test]
    fn cursor_between_two_quoted_identifiers_extracts_nothing_bogus() {
        //                0         1         2         3         4
        //                0123456789012345678901234567890123456789012345
        let text = "    A: Record \"X\"; B: Record \"Y\";\n";
        let semicolon = text.find(';').unwrap() as u32;
        let word = cursor_word(text, semicolon);
        assert!(
            word.is_empty() || word == "X" || word == "Y",
            "must not synthesize a cross-identifier word, got {word:?}"
        );
        assert!(
            !word.contains("Record"),
            "must not span from one identifier to the next, got {word:?}"
        );
        // Inside each identifier the correct name is still extracted.
        let x_pos = text.find("\"X\"").unwrap() as u32 + 1;
        assert_eq!(cursor_word(text, x_pos), "X");
        let y_pos = text.find("\"Y\"").unwrap() as u32 + 1;
        assert_eq!(cursor_word(text, y_pos), "Y");
    }

    #[test]
    fn words_inside_comments_and_literals_are_ignored() {
        let comment = "    // Customer is used here\n";
        let offset = comment.find("Customer").unwrap() as u32 + 2;
        assert_eq!(cursor_word(comment, offset), "");

        let literal = "    Message('Customer was posted');\n";
        let offset = literal.find("Customer").unwrap() as u32 + 2;
        assert_eq!(cursor_word(literal, offset), "");

        // A real identifier on the same line is still extracted.
        let code = "    Cust: Record Customer; // Customer record\n";
        let offset = code.find("Record Customer").unwrap() as u32 + 8;
        assert_eq!(cursor_word(code, offset), "Customer");
    }

    #[test]
    fn add_using_not_offered_for_a_type_name_inside_a_comment() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[make_entry_with_namespace(
            ObjectKind::Table,
            18,
            "Customer",
            "Microsoft.Sales",
        )]);

        let al_code =
            "namespace MyApp;\n\ncodeunit 50100 Test\n{\n    // Customer lives elsewhere\n}\n";
        let uri = Url::parse("file:///test/Comment.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let character = al_code.lines().nth(4).unwrap().find("Customer").unwrap() as u32 + 2;
        let range = Range {
            start: super::super::Position { line: 4, character },
            end: super::super::Position { line: 4, character },
        };
        assert!(source_action_add_using(&ws, &uri, al_code, range).is_empty());
    }
}
