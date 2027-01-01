//! JSONC pre-processing shared by everything that parses `.vscode/launch.json`
//! and `.zed/debug.json` (`//` line comments, `/* … */` block comments, and
//! trailing commas).

/// Strip `//` single-line and `/* … */` block comments from a JSONC string.
///
/// Comment characters inside string literals are left untouched. Newlines
/// inside block comments are preserved so downstream parse errors keep
/// meaningful line numbers. After stripping comments the result is passed
/// through [`strip_trailing_commas`] before being returned.
pub fn strip_json_comments(input: &str) -> String {
    normalize(input, false).0
}

/// Prepare app.json for serde without losing UTF-16 columns. The flag records
/// comments before or inside the root value, as reported by alc. An unfinished block must still fail JSON parsing.
pub fn normalize_manifest(input: &str) -> (String, bool) {
    normalize(input, true)
}

fn normalize(input: &str, manifest: bool) -> (String, bool) {
    let mut first_comment = None;
    let mut result = String::with_capacity(input.len());
    let mut in_string = false;
    let mut escape_next = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if escape_next {
            result.push(c);
            escape_next = false;
            continue;
        }
        if c == '\\' && in_string {
            result.push(c);
            escape_next = true;
            continue;
        }
        if c == '"' {
            in_string = !in_string;
            result.push(c);
            continue;
        }
        if !in_string && c == '/' && matches!(chars.peek(), Some('/' | '*')) {
            first_comment.get_or_insert(result.len());
            let block = chars.next() == Some('*');
            if manifest {
                result.push_str("  ");
            }
            let mut closed = false;
            let mut previous = '\0';
            for cc in chars.by_ref() {
                if cc == '\n' || (manifest && cc == '\r') {
                    result.push(cc);
                    if !block {
                        break;
                    }
                } else if manifest {
                    // Whitespace keeps adjacent tokens (e.g. 1/*...*/2) apart.
                    result.push_str(if cc.len_utf16() == 2 { "  " } else { " " });
                }
                if block && previous == '*' && cc == '/' {
                    closed = true;
                    break;
                }
                previous = cc;
            }
            if manifest && block && !closed {
                return (input.to_owned(), false);
            }
            continue;
        }
        result.push(c);
    }

    let comments = first_comment.is_some_and(|at| at < result.trim_end().len());
    (remove_trailing_commas(&result, manifest), comments)
}

/// Remove trailing commas before `]` or `}` in a JSON string.
///
/// Operates on bytes for position tracking but reconstructs valid UTF-8.
/// All structurally significant characters (`"`, `\`, `,`, `]`, `}`,
/// whitespace) are single-byte ASCII, so multi-byte UTF-8 continuation
/// bytes (0x80–0xFF) never match these and pass through unaffected.
pub fn strip_trailing_commas(input: &str) -> String {
    remove_trailing_commas(input, false)
}

fn remove_trailing_commas(input: &str, manifest: bool) -> String {
    // Collect bytes and convert at the end to avoid corrupting multi-byte
    // sequences via `bytes[i] as char`.
    let mut result: Vec<u8> = Vec::with_capacity(input.len());
    let mut in_string = false;
    let mut escape_next = false;
    let bytes = input.as_bytes();
    let len = bytes.len();

    for i in 0..len {
        let b = bytes[i];
        if escape_next {
            result.push(b);
            escape_next = false;
            continue;
        }
        if b == b'\\' && in_string {
            result.push(b);
            escape_next = true;
            continue;
        }
        if b == b'"' {
            in_string = !in_string;
            result.push(b);
            continue;
        }
        if !in_string && b == b',' {
            let mut j = i + 1;
            while j < len && matches!(bytes[j], b' ' | b'\t' | b'\n' | b'\r') {
                j += 1;
            }
            if j < len && (bytes[j] == b']' || bytes[j] == b'}') {
                if manifest {
                    // A trailing comma needs a preceding element. Keep [,] and
                    // [1,,] invalid and retain columns for subsequent keys.
                    if matches!(
                        input[..i].trim_end().as_bytes().last(),
                        Some(b'[' | b'{' | b',')
                    ) {
                        result.push(b);
                    } else {
                        result.push(b' ');
                    }
                }
                continue;
            }
        }
        result.push(b);
    }

    // Removing ASCII commas cannot split a UTF-8 sequence.
    String::from_utf8(result).expect("UTF-8 invariant maintained by strip logic")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_single_line_comments() {
        let input = r#"{ // a comment
            "key": "value"
        }"#;
        let result = strip_json_comments(input);
        assert!(!result.contains("// a comment"));
        assert!(result.contains("\"key\": \"value\""));
    }

    /// `/* … */` block comments are valid in VS Code's `launch.json` and were
    /// previously a parse error that blocked project loading entirely.
    #[test]
    fn strips_block_comments() {
        let input = "{ /* block\n   comment */ \"key\": /* inline */ \"value\" }";
        let result = strip_json_comments(input);
        assert!(!result.contains("block"));
        assert!(!result.contains("inline"));
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed["key"], "value");
    }

    #[test]
    fn block_comment_markers_inside_strings_are_preserved() {
        let input = r#"{"glob": "src/*.al", "note": "/* not a comment */"}"#;
        assert_eq!(strip_json_comments(input), input);
    }

    /// A `"` inside a block comment is comment text, not the start of a
    /// string. If the scanner toggled `in_string` on it, an odd number of
    /// quotes inside comments would desynchronise the rest of the document —
    /// every later `//`, `/*` and trailing comma would be misclassified.
    #[test]
    fn quotes_inside_block_comments_do_not_desynchronise_string_state() {
        let input = concat!(
            "{\n",
            "  /* the user's \"note\" — one unbalanced \" here */\n",
            "  \"key\": \"value\", // trailing \" quote in a line comment\n",
            "}"
        );
        let result = strip_json_comments(input);
        assert!(!result.contains("note"), "block comment must be stripped");
        assert!(!result.contains("//"), "line comment must be stripped");
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed["key"], "value");
    }

    #[test]
    fn unterminated_block_comment_consumes_to_end_without_panicking() {
        let input = "{ \"key\": 1 } /* dangling";
        let result = strip_json_comments(input);
        let parsed: serde_json::Value = serde_json::from_str(result.trim()).unwrap();
        assert_eq!(parsed["key"], 1);
    }

    #[test]
    fn preserves_slashes_in_strings() {
        let input = r#"{"url": "https://example.com"}"#;
        let result = strip_json_comments(input);
        assert_eq!(result, input);
    }

    #[test]
    fn strips_trailing_commas_object() {
        let input = r#"{"a": 1, "b": 2,}"#;
        let result = strip_trailing_commas(input);
        assert_eq!(result, r#"{"a": 1, "b": 2}"#);
    }

    #[test]
    fn strips_trailing_commas_array() {
        let input = r#"[1, 2, 3,]"#;
        let result = strip_trailing_commas(input);
        assert_eq!(result, r#"[1, 2, 3]"#);
    }

    #[test]
    fn preserves_commas_in_strings() {
        let input = r#"{"key": "a,b,c,"}"#;
        let result = strip_trailing_commas(input);
        assert_eq!(result, input);
    }

    #[test]
    fn handles_multibyte_utf8() {
        let input = r#"{"name": "Ünïcödé",}"#;
        let result = strip_json_comments(input);
        assert!(result.contains("Ünïcödé"));
        assert!(!result.contains(",}"));
    }
}
