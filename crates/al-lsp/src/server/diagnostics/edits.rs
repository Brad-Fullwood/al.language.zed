//! Rebase the last compiler findings onto an accepted buffer edit. The
//! editor replaces its whole list even for the first, syntax-only report.

use std::cell::OnceCell;
use std::collections::HashMap;

use al_syntax::context::after_trivia;
use tower_lsp::lsp_types::{Diagnostic, NumberOrString, Position, Range};
use tree_sitter::{InputEdit, Point};

use super::CachedSemanticDiagnostics;

pub(super) fn advance(mut pos: Position, text: &str) -> Position {
    for ch in text.chars() {
        if ch == '\n' {
            pos.line += 1;
            pos.character = 0;
        } else {
            pos.character += ch.len_utf16() as u32;
        }
    }
    pos
}

/// Return false when the replacement touches the diagnostic itself.
pub(super) fn remap_untouched(range: &mut Range, before: Range, end: Position) -> bool {
    if range.start >= before.end {
        let shift = |pos: Position| {
            Position::new(
                end.line + (pos.line - before.end.line),
                if pos.line == before.end.line {
                    end.character + (pos.character - before.end.character)
                } else {
                    pos.character
                },
            )
        };
        *range = Range::new(shift(range.start), shift(range.end));
        true
    } else {
        range.end <= before.start
    }
}

fn position(source: &str, byte: usize, point: Point) -> Position {
    let prefix = &source[byte - point.column..byte];
    Position::new(
        point.row as u32,
        al_syntax::byte_col_to_utf16_col(prefix, point.column),
    )
}

impl CachedSemanticDiagnostics {
    pub(crate) fn remap(&mut self, old: &str, new: &str, edit: InputEdit) {
        if self.diagnostics.is_empty()
            || (edit.start_byte == edit.old_end_byte && edit.start_byte == edit.new_end_byte)
        {
            return;
        }
        let before = Range::new(
            position(old, edit.start_byte, edit.start_position),
            position(old, edit.old_end_byte, edit.old_end_position),
        );
        let end = position(new, edit.new_end_byte, edit.new_end_position);
        let inserted = &new[edit.start_byte..edit.new_end_byte];
        let recovery = OnceCell::new();
        let lines = OnceCell::new();
        self.diagnostics.retain_mut(|d| {
            // A document-level finding (e.g. an unavailable compiler) has
            // no source site to move.
            if d.range == Range::default() {
                return true;
            }
            if d.range.start >= before.end && repaired_token(d, inserted) {
                let anchors =
                    recovery.get_or_init(|| recovery_sites(before.end, &old[edit.old_end_byte..]));
                if anchors.contains(&d.range.start) {
                    return false;
                }
            }
            if extends_identifier(d, before, inserted) {
                return false;
            }
            if remap_untouched(&mut d.range, before, end) {
                return true;
            }

            // A full replacement or a batch can surround unchanged lines.
            // Match only unique, intact lines inside both changed regions.
            // Ambiguous or edited sites wait for the next compiler pass.
            if d.range.start.line != d.range.end.line
                || d.range.start.line <= before.start.line
                || d.range.end.line >= before.end.line
            {
                return false;
            }
            let moves = lines.get_or_init(|| {
                moved_lines(
                    &old[edit.start_byte..edit.old_end_byte],
                    inserted,
                    before.start.line,
                )
            });
            let Some(&(line, from, to)) = moves.get(&d.range.start.line) else {
                return false;
            };
            if d.range.start.character < from {
                return false;
            }
            let shift = |p: Position| Position::new(line, to + (p.character - from));
            d.range = Range::new(shift(d.range.start), shift(d.range.end));
            true
        });
    }
}

/// The compiler anchors missing punctuation or expressions on a following
/// token. A repair can therefore leave the highlighted text unchanged.
fn repaired_token(d: &Diagnostic, inserted: &str) -> bool {
    match &d.code {
        Some(NumberOrString::String(code)) => match code.as_str() {
            al_syntax::ALC_MISSING_SEMICOLON_CODE => after_trivia(inserted).starts_with(';'),
            al_syntax::ALC_EXPECTED_TOKEN_CODE => d
                .message
                .strip_prefix("Syntax error, '")
                .and_then(|s| s.strip_suffix("' expected"))
                .is_some_and(|token| after_trivia(inserted).contains(token)),
            "AL0224" => !after_trivia(inserted).is_empty(),
            _ => false,
        },
        _ => false,
    }
}

fn recovery_sites(end: Position, suffix: &str) -> [Position; 2] {
    let first = after_trivia(suffix);
    // In an incomplete exit(; the expression error lands on the semicolon
    // and the missing ')' can be reported on the statement after it.
    let second = first.strip_prefix(';').map_or(first, after_trivia);
    [first, second].map(|token| advance(end, &suffix[..suffix.len() - token.len()]))
}

fn extends_identifier(d: &Diagnostic, before: Range, inserted: &str) -> bool {
    fn part(ch: char) -> bool {
        ch == '_' || ch.is_alphanumeric()
    }
    // Completing a partial identifier can fix an unknown name by inserting
    // at its boundary, without replacing any of its existing characters.
    matches!(&d.code, Some(NumberOrString::String(code))
        if matches!(code.as_str(), "AL0118" | "AL0132" | "AL0185"))
        && ((d.range.end == before.start && inserted.starts_with(part))
            || (d.range.start == before.end
                && (inserted.ends_with(part) || inserted.ends_with('.'))))
}

fn moved_lines(old: &str, new: &str, base: u32) -> HashMap<u32, (u32, u32, u32)> {
    fn unique(text: &str, base: u32) -> HashMap<&str, Option<(u32, u32)>> {
        let mut lines = HashMap::new();
        for (i, line) in text.split_inclusive('\n').enumerate().skip(1) {
            if !line.ends_with('\n') {
                break;
            }
            // split_inclusive keeps the terminator. LF and CRLF have the
            // same LSP positions, including in a restored editor buffer.
            let line = line.trim_end_matches(['\r', '\n']);
            let content = line.trim_start();
            if !content.is_empty() {
                let indent = line[..line.len() - content.len()].encode_utf16().count();
                lines
                    .entry(content)
                    .and_modify(|site| *site = None)
                    .or_insert(Some((base + i as u32, indent as u32)));
            }
        }
        lines
    }
    let new_lines = unique(new, base);
    unique(old, base)
        .into_iter()
        .filter_map(|(text, site)| {
            let (line, from) = site?;
            let (target, to) = (*new_lines.get(text)?)?;
            Some((line, (target, from, to)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_syntax::AlParser;

    fn finding(code: &str, line: u32, start: u32, end: u32) -> Diagnostic {
        Diagnostic {
            code: Some(NumberOrString::String(code.into())),
            range: Range::new(Position::new(line, start), Position::new(line, end)),
            message: if code == "AL0104" {
                "Syntax error, ')' expected".into()
            } else {
                code.into()
            },
            ..Default::default()
        }
    }

    fn remap(old: &str, new: &str, diagnostics: Vec<Diagnostic>) -> Vec<Diagnostic> {
        let symbols: &[&str] = &[];
        let tree = AlParser::parse_editor_tree(old, symbols, None);
        let (_, _, span) = AlParser::parse_editor_edit(new, symbols, old, tree);
        let mut cached = CachedSemanticDiagnostics {
            diagnostics,
            compiled_buffer: None,
            deferred: None,
        };
        cached.remap(old, new, span);
        cached.diagnostics
    }

    #[test]
    fn rebase_unchanged_spans_on_both_sides_in_utf16() {
        let old = "Bad(); É😅(); Foo();\r\nEnd;";
        let new = "Bad(); Good();\r\n/* 🍒 */ Foo();\r\nEnd;";
        let earlier = finding("AL0118", 0, 0, 3);
        let issue = finding("AL0122", 0, 7, 10);
        let later = finding("AL0118", 0, 14, 17);
        let original = vec![earlier.clone(), issue, later, finding("AA0005", 1, 0, 3)];
        assert_eq!(remap(old, old, original.clone()), original);
        let shifted = remap(old, new, original);
        assert_eq!(
            shifted,
            [
                earlier.clone(),
                finding("AL0118", 1, 9, 12),
                finding("AA0005", 2, 0, 3)
            ]
        );
        assert_eq!(
            remap(new, old, shifted),
            [
                earlier,
                finding("AL0118", 0, 14, 17),
                finding("AA0005", 1, 0, 3)
            ]
        );
    }

    #[test]
    fn restoring_an_overlay_moves_only_unique_intact_lines_across_line_endings() {
        let old = "// 📦\n  Bad();\n  /* 🍒 */ Missing();\n  Bad();\n  Fixed();\n";
        let new = "/* 🍒 */\r\nBad();\r\nBad();\r\n    /* 🍒 */ Missing();\r\nOk();\r\n";
        let moved = remap(
            old,
            new,
            vec![
                finding("AL0118", 1, 2, 5),
                finding("AL0118", 2, 11, 18),
                finding("AL0118", 4, 2, 7),
            ],
        );
        assert_eq!(moved, [finding("AL0118", 3, 13, 20)]);
        assert_eq!(remap(new, old, moved), [finding("AL0118", 2, 11, 18)]);
    }

    #[test]
    fn updating_a_name_at_either_edge_expires_only_that_name() {
        for (old, new, code) in [
            ("Get();", "Getter();", "AL0118"),
            ("Get();", "Rec.Get();", "AL0118"),
            ("Get();", "Get2();", "AL0132"),
            ("Get;", "Get_Record;", "AL0185"),
            ("Get();", "Göt();", "AL0118"),
        ] {
            let document = finding("unavailable", 0, 0, 0);
            assert_eq!(
                remap(old, new, vec![document.clone(), finding(code, 0, 0, 3)]),
                [document],
                "{old} -> {new}"
            );
        }
    }

    #[test]
    fn a_semicolon_repairs_only_the_next_token_across_comments() {
        let old = "A() // ;\r\n  /* ;\r\n     🐦 */ B()\r\nC();";
        let errors = vec![finding("AL0111", 2, 11, 12), finding("AL0111", 3, 0, 1)];
        let note = old.replace("A()", "A() /* ; */");
        assert_eq!(remap(old, &note, errors.clone()), errors);
        let new = old.replace("A()", "A();");
        assert_eq!(remap(old, &new, errors), [finding("AL0111", 3, 0, 1)]);
    }

    #[test]
    fn closing_a_call_removes_secondary_errors_on_the_next_statement() {
        let old = "exit(; // 🐦\n end;\nBad();";
        let errors = vec![
            finding("AL0224", 0, 5, 6),
            finding("AL0104", 1, 1, 4),
            finding("AL0104", 2, 0, 3),
        ];
        let note = old.replace("exit(", "exit(/* ) */");
        let annotated = remap(old, &note, errors.clone());
        assert_eq!(annotated.len(), 3);
        assert_eq!(annotated[0], finding("AL0224", 0, 12, 13));
        let fixed = old.replace("exit(", "exit(43)");
        assert_eq!(remap(old, &fixed, errors), [finding("AL0104", 2, 0, 3)]);
    }

    #[test]
    fn two_changes_around_a_line_keep_only_unambiguous_sites() {
        let old = "begin\n  Bad();\n  Repeat();\n  Repeat();\n  Other();\nend;";
        let new = "// 📦\nbegin\n\tRepeat();\n\tBad();\n\tOther();\n\tOther();\nend; // 🐦";
        let errors = vec![
            finding("AL0118", 1, 2, 5),
            finding("AL0118", 3, 2, 8),
            finding("AL0118", 4, 2, 7),
        ];
        assert_eq!(remap(old, new, errors), [finding("AL0118", 3, 1, 4)]);
    }
}
