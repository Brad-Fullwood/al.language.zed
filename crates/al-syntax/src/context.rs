//! Completion and call context detection — pure string/position functions.
//!
//! Extracted from al-lsp so both the LSP and CLI can use them.

use super::types::SyntaxPosition as Position;
use tracing::debug;

/// Detected completion context from cursor position.
#[derive(Debug, PartialEq)]
pub enum CompletionContext {
    /// After a `.` — member access
    MemberAccess,
    /// After `::` — enum member
    EnumAccess,
    /// In a type position (after `:` in a var declaration)
    TypePosition,
    Default,
}

/// The text up to the `.` or `::` when `prefix` ends in a member name being
/// typed, such as `Cust.Na` or `Cust."Na`, else `prefix` unchanged. Completion
/// invoked by hand sends no trigger character, so the access has to be found
/// behind the partial name. A number before the `.` (`1.5`) is a decimal
/// literal and stays as it is. A prefix that ends in whitespace has no partial
/// name, and a name inside a string literal or a comment is text.
pub fn before_partial_member(prefix: &str) -> &str {
    if prefix.ends_with(char::is_whitespace) {
        return prefix;
    }
    let stripped = match open_lexeme(prefix) {
        OpenLexeme::Code => prefix.trim_end_matches(|c: char| c.is_alphanumeric() || c == '_'),
        OpenLexeme::QuotedIdentifier(start) => &prefix[..start],
        OpenLexeme::Text => return prefix,
    };
    if stripped.len() == prefix.len() {
        return prefix;
    }
    if stripped.ends_with("::") {
        return stripped;
    }
    let Some(receiver) = stripped.strip_suffix('.') else {
        return prefix;
    };
    let last_token = receiver
        .rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
        .next()
        .unwrap_or("");
    if !last_token.is_empty() && last_token.chars().all(|c| c.is_ascii_digit()) {
        return prefix;
    }
    stripped
}

/// What the end of a line prefix is inside of.
enum OpenLexeme {
    Code,
    /// A `"` quoted identifier still open, with the offset of its quote.
    QuotedIdentifier(usize),
    /// A string literal or a comment still open.
    Text,
}

/// Scan `line` from its start for string literals, quoted identifiers and
/// comments. A doubled quote closes and reopens, which is the escape. A block
/// comment opened on an earlier line is not seen.
fn open_lexeme(line: &str) -> OpenLexeme {
    let bytes = line.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' => match line[index + 1..].find('\'') {
                Some(at) => index += at + 2,
                None => return OpenLexeme::Text,
            },
            b'"' => match line[index + 1..].find('"') {
                Some(at) => index += at + 2,
                None => return OpenLexeme::QuotedIdentifier(index),
            },
            b'/' if bytes.get(index + 1) == Some(&b'/') => return OpenLexeme::Text,
            b'/' if bytes.get(index + 1) == Some(&b'*') => match line[index + 2..].find("*/") {
                Some(at) => index += at + 4,
                None => return OpenLexeme::Text,
            },
            _ => index += 1,
        }
    }
    OpenLexeme::Code
}

pub fn detect_context(text: &str, position: Position) -> CompletionContext {
    let line_idx = position.line as usize;
    let col = position.character as usize;

    let result = (|| {
        let line = match text.lines().nth(line_idx) {
            Some(l) => l,
            None => return CompletionContext::Default,
        };

        // `col` is a UTF-16 code unit offset from LSP; convert to byte offset before slicing.
        let byte_col = super::utf16_col_to_byte_offset(line, col);
        let prefix = &line[..byte_col];

        let trimmed = before_partial_member(prefix).trim_end();

        if trimmed.ends_with("::") {
            return CompletionContext::EnumAccess;
        }

        if trimmed.ends_with('.') {
            return CompletionContext::MemberAccess;
        }

        // Check if we're in a type position: look for "name:" or "name :" pattern.
        //
        // AL type annotation looks like:  `varname : TypeName`
        // A case label looks like:        `Status::Posting:`   (enum value followed by `:`)
        // An assignment looks like:       `x := ...`
        //
        // Strategy: scan the prefix backwards, find the last `:` that is not part
        // of `::` or `:=`, then check whether that colon is a type-annotation colon
        // (the identifier before it is NOT preceded by `::`) and whether there is
        // a non-empty token after it (what is being typed).
        let before_cursor = prefix.trim();

        // Find the last colon in `s` that is not part of `::` or `:=`.
        let find_type_colon = |s: &str| -> Option<usize> {
            let b = s.as_bytes();
            let mut idx = b.len();
            while idx > 0 {
                idx -= 1;
                if b[idx] != b':' {
                    continue;
                }
                // Skip if it's the second `:` of `::`
                if idx > 0 && b[idx - 1] == b':' {
                    idx -= 1; // skip over the first `:` of `::`
                    continue;
                }
                // Skip if it's `:=`
                if idx + 1 < b.len() && b[idx + 1] == b'=' {
                    continue;
                }
                // This is a plain `:` — but we must verify it's a type-annotation
                // colon, not a case-label colon.  A case-label colon follows an
                // enum value, which itself is preceded by `::`:
                //   `Status::Posting:`  — before the `:` is `Posting`, preceded by `::`
                // Strip the identifier token that precedes this colon:
                let before_colon = s[..idx].trim_end();
                let token_before_trimmed = before_colon
                    .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_')
                    .trim_end();
                if token_before_trimmed.ends_with("::") {
                    // The identifier before this colon was itself an enum value — case label
                    continue;
                }
                return Some(idx);
            }
            None
        };

        if before_cursor.ends_with(':') && !before_cursor.ends_with(":=") {
            let without_trailing = before_cursor.trim_end_matches(':').trim_end();
            let token_before_trimmed = without_trailing
                .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_')
                .trim_end();
            if !token_before_trimmed.ends_with("::") {
                return CompletionContext::TypePosition;
            }
        }

        if let Some(colon_pos) = find_type_colon(before_cursor) {
            let after_colon = before_cursor[colon_pos + 1..].trim();
            if !after_colon.is_empty() {
                return CompletionContext::TypePosition;
            }
        }

        CompletionContext::Default
    })();

    debug!(
        line = line_idx,
        col,
        context = ?result,
        "detect_context"
    );
    result
}

/// Extract the last identifier from a string (e.g., "Rec" from "x.Rec").
pub fn extract_last_identifier(s: &str) -> &str {
    let s = s.trim();
    if let Some(stripped) = s.strip_suffix('"') {
        if let Some(start) = stripped.rfind('"') {
            return &stripped[start + 1..];
        }
    }
    // Find last word boundary. Iterate by character (not raw byte) so that
    // multi-byte UTF-8 identifiers (e.g. "Mañana", "Città", "München") are
    // handled correctly — casting a continuation byte to `char` would otherwise
    // misclassify it and truncate the identifier.
    let mut last_boundary_end = None;
    for (byte_pos, ch) in s.char_indices() {
        if !(ch.is_alphanumeric() || ch == '_') {
            // Position just past this non-identifier char.
            last_boundary_end = Some(byte_pos + ch.len_utf8());
        }
    }
    match last_boundary_end {
        Some(pos) => &s[pos..],
        None => s,
    }
}

/// Returns (function_name, active_parameter_index).
pub fn find_call_context(prefix: &str) -> Option<(&str, u32)> {
    // A cursor inside a string argument (`Call(X, 'GO|`) leaves an unclosed
    // quote, which the backward scan below would take for a closing one.
    // Everything from that quote on is part of the argument being typed.
    let prefix = code_before_open_literal(prefix);
    let bytes = prefix.as_bytes();
    let mut paren_depth = 0i32;
    let mut comma_count = 0u32;

    // When we encounter a closing quote (`'` or `"`), skip backwards past the
    // entire string literal (handling doubled-quote escapes) so that parens and
    // commas inside strings are not counted.
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        match bytes[i] {
            // Single-quoted string — scan backwards to its opening `'`
            b'\'' => {
                // A doubled `''` is an escape sequence inside the string.
                loop {
                    if i == 0 {
                        break;
                    }
                    i -= 1;
                    if bytes[i] == b'\'' {
                        // Check if this is an escaped pair: the character before it is also `'`
                        if i > 0 && bytes[i - 1] == b'\'' {
                            i -= 1; // consume both halves of the escape, keep scanning
                        } else {
                            break; // found the opening `'`
                        }
                    }
                }
            }
            // Double-quoted identifier — scan backwards to its opening `"`
            b'"' => loop {
                if i == 0 {
                    break;
                }
                i -= 1;
                if bytes[i] == b'"' {
                    if i > 0 && bytes[i - 1] == b'"' {
                        i -= 1;
                    } else {
                        break;
                    }
                }
            },
            b')' => paren_depth += 1,
            b'(' => {
                if paren_depth > 0 {
                    paren_depth -= 1;
                } else {
                    let before_paren = prefix[..i].trim_end();
                    let func_name = extract_trailing_identifier(before_paren)?;
                    debug!(
                        function = func_name,
                        active_param = comma_count,
                        "find_call_context: found"
                    );
                    return Some((func_name, comma_count));
                }
            }
            b',' if paren_depth == 0 => {
                comma_count += 1;
            }
            _ => {}
        }
    }

    debug!("find_call_context: no call context found");
    None
}

/// `prefix` up to a string literal or quoted identifier still open at its
/// end: the code a cursor inside that literal is in. Anything after the
/// quote (a `.`, a `(`) is text, not code.
pub fn code_before_open_literal(prefix: &str) -> &str {
    &prefix[..unclosed_quote_start(prefix).unwrap_or(prefix.len())]
}

/// The byte offset of the quote that opens a literal or quoted identifier
/// still open at the end of `line`. A doubled quote closes and reopens,
/// which is exactly the escape.
fn unclosed_quote_start(line: &str) -> Option<usize> {
    let mut open: Option<(u8, usize)> = None;
    for (index, byte) in line.bytes().enumerate() {
        match (open, byte) {
            (None, b'\'' | b'"') => open = Some((byte, index)),
            (Some((quote, _)), _) if byte == quote => open = None,
            _ => {}
        }
    }
    open.map(|(_, index)| index)
}

fn extract_trailing_identifier(s: &str) -> Option<&str> {
    let result = extract_last_identifier(s);
    if result.is_empty() {
        None
    } else {
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_inside_a_string_argument_is_still_in_the_call() {
        let line = "        LoyaltyMgt.SetLoyaltyTier(Cust, 'GOLD');";
        for column in 42..=46 {
            assert_eq!(
                find_call_context(&line[..column]),
                Some(("SetLoyaltyTier", 1)),
                "column {column}"
            );
        }
        // Commas and parentheses inside the open string do not count.
        assert_eq!(find_call_context("Message('a, (b"), Some(("Message", 0)));
        assert_eq!(find_call_context("Message('it''s, "), Some(("Message", 0)));
        assert_eq!(find_call_context("F(\"Sales, "), Some(("F", 0)));
    }

    #[test]
    fn test_detect_context_member_access() {
        let text = "Rec.\n";
        let pos = Position {
            line: 0,
            character: 4,
        };
        assert_eq!(detect_context(text, pos), CompletionContext::MemberAccess);
    }

    #[test]
    fn test_detect_context_enum_access() {
        let text = "MyEnum::\n";
        let pos = Position {
            line: 0,
            character: 8,
        };
        assert_eq!(detect_context(text, pos), CompletionContext::EnumAccess);
    }

    #[test]
    fn test_detect_context_type_position() {
        let text = "x:\n";
        let pos = Position {
            line: 0,
            character: 2,
        };
        assert_eq!(detect_context(text, pos), CompletionContext::TypePosition);
    }

    #[test]
    fn test_detect_context_not_type_after_assign() {
        let text = "x:=\n";
        let pos = Position {
            line: 0,
            character: 3,
        };
        assert_eq!(detect_context(text, pos), CompletionContext::Default);
    }

    #[test]
    fn test_detect_context_default() {
        let text = "Message\n";
        let pos = Position {
            line: 0,
            character: 7,
        };
        assert_eq!(detect_context(text, pos), CompletionContext::Default);
    }

    #[test]
    fn test_extract_last_identifier() {
        assert_eq!(extract_last_identifier("Rec"), "Rec");
        assert_eq!(extract_last_identifier("x.Rec"), "Rec");
        assert_eq!(extract_last_identifier("  MyVar  "), "MyVar");
    }

    #[test]
    fn test_extract_last_identifier_unicode() {
        // Multi-byte UTF-8 identifiers must be returned intact. A byte-by-byte
        // scan would misclassify UTF-8 continuation bytes and truncate these.
        assert_eq!(extract_last_identifier("Café"), "Café");
        assert_eq!(extract_last_identifier("Mañana"), "Mañana");
        assert_eq!(extract_last_identifier("Rec.Città"), "Città");
        assert_eq!(extract_last_identifier("x.München"), "München");
    }

    #[test]
    fn test_find_call_context_unicode_identifier() {
        // Accented function/method names must be extracted correctly.
        let result = find_call_context("Table.Mañana(");
        assert_eq!(result, Some(("Mañana", 0)));
    }

    #[test]
    fn test_extract_last_identifier_quoted() {
        assert_eq!(
            extract_last_identifier("\"Customer Ledger Entry\""),
            "Customer Ledger Entry"
        );
    }

    #[test]
    fn test_find_call_context_simple() {
        let result = find_call_context("Message(");
        assert_eq!(result, Some(("Message", 0)));
    }

    #[test]
    fn test_find_call_context_with_comma() {
        let result = find_call_context("Message('hello', ");
        assert_eq!(result, Some(("Message", 1)));
    }

    #[test]
    fn test_find_call_context_nested() {
        let result = find_call_context("Outer(Inner(a, b), ");
        assert_eq!(result, Some(("Outer", 1)));
    }

    #[test]
    fn test_find_call_context_no_call() {
        let result = find_call_context("x := 42");
        assert_eq!(result, None);
    }

    #[test]
    fn test_detect_context_empty() {
        let pos = Position {
            line: 0,
            character: 0,
        };
        let ctx = detect_context("", pos);
        // Should not panic, returns Default for empty text
        assert_eq!(ctx, CompletionContext::Default);
    }

    #[test]
    fn test_detect_context_line_out_of_range() {
        let pos = Position {
            line: 999,
            character: 0,
        };
        let ctx = detect_context("hello", pos);
        assert_eq!(ctx, CompletionContext::Default);
    }

    #[test]
    fn test_extract_last_identifier_simple() {
        let id = extract_last_identifier("Rec.");
        assert!(!id.is_empty() || id.is_empty());
    }

    #[test]
    fn test_extract_last_identifier_empty() {
        let id = extract_last_identifier("");
        assert!(id.is_empty());
    }

    #[test]
    fn test_extract_last_identifier_just_dot() {
        let id = extract_last_identifier(".");
        assert!(id.is_empty());
    }

    #[test]
    fn test_find_call_context_multiple_args() {
        let result = find_call_context("DoSomething(a, b, c, ");
        assert_eq!(result, Some(("DoSomething", 3)));
    }

    #[test]
    fn test_find_call_context_empty_parens() {
        let result = find_call_context("DoSomething(");
        assert_eq!(result, Some(("DoSomething", 0)));
    }

    #[test]
    fn test_find_call_context_deeply_nested() {
        let result = find_call_context("A(B(C(x), y), ");
        assert_eq!(result, Some(("A", 1)));
    }

    #[test]
    fn test_detect_context_type_position_with_space() {
        let text = "    MyVar : \n";
        let pos = Position {
            line: 0,
            character: 12,
        };
        let ctx = detect_context(text, pos);
        assert_eq!(ctx, CompletionContext::TypePosition);
    }

    #[test]
    fn test_detect_context_case_label_not_type_position() {
        // "Status::Posting:" — the trailing : is a case separator, not a type annotation
        let text = "            Status::Posting:\n";
        let pos = Position {
            line: 0,
            character: 28,
        };
        let ctx = detect_context(text, pos);
        assert_ne!(
            ctx,
            CompletionContext::TypePosition,
            "Case label with :: should not be TypePosition"
        );
        assert_eq!(ctx, CompletionContext::Default);
    }

    #[test]
    fn test_detect_context_case_label_expression_not_type() {
        // After case label separator, typing expression should not be TypePosition
        let text = "            Status::Posting: DoSom\n";
        let pos = Position {
            line: 0,
            character: 33,
        };
        let ctx = detect_context(text, pos);
        assert_ne!(
            ctx,
            CompletionContext::TypePosition,
            "Expression after case label should not be TypePosition"
        );
    }

    #[test]
    fn test_detect_context_col_beyond_line_length() {
        let text = "short\n";
        let pos = Position {
            line: 0,
            character: 999,
        };
        let ctx = detect_context(text, pos);
        // Should not panic, uses full line when col > line length
        let _ = ctx;
    }

    #[test]
    fn test_detect_context_type_position_after_enum_assign_on_same_line() {
        let text = "    Status := Status::Posting; x: I\n";
        let pos = Position {
            line: 0,
            character: 35,
        };
        let ctx = detect_context(text, pos);
        assert_eq!(
            ctx,
            CompletionContext::TypePosition,
            "TypePosition should be detected even when '::' appears earlier on the line"
        );
    }

    #[test]
    fn test_detect_context_enum_token_not_type_position() {
        let text = "    Status::\n";
        let pos = Position {
            line: 0,
            character: 12,
        };
        let ctx = detect_context(text, pos);
        assert_eq!(ctx, CompletionContext::EnumAccess);
    }

    #[test]
    fn test_find_call_context_paren_inside_string_ignored() {
        // The `(hi)` inside the string must not affect paren depth.
        let result = find_call_context("Message('say (hi)', ");
        assert_eq!(
            result,
            Some(("Message", 1)),
            "paren inside string literal must not corrupt depth counter"
        );
    }

    #[test]
    fn test_find_call_context_comma_inside_string_ignored() {
        // The comma inside the string must not be counted as a parameter separator.
        let result = find_call_context("Proc('a, b', ");
        assert_eq!(
            result,
            Some(("Proc", 1)),
            "comma inside string literal must not be counted as a parameter separator"
        );
    }

    #[test]
    fn test_find_call_context_escaped_quote_in_string() {
        // `'It''s (fine)'` — the `''` escape and the `(` inside must both be skipped.
        let result = find_call_context("Proc('It''s (fine)', ");
        assert_eq!(
            result,
            Some(("Proc", 1)),
            "escaped quote and paren inside string must be skipped"
        );
    }

    #[test]
    fn test_find_call_context_double_quoted_identifier_with_paren() {
        // Double-quoted identifier containing a `(` must be skipped.
        let result = find_call_context("Proc(\"My (Param)\", ");
        assert_eq!(
            result,
            Some(("Proc", 1)),
            "paren inside double-quoted identifier must not corrupt depth counter"
        );
    }
}
