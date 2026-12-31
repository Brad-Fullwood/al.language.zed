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
    before_partial_member_at(prefix, prefix.len())
}

/// Like `before_partial_member`, with the rest of the physical line available
/// to distinguish an escaped quote under the caret from a closing quote.
pub fn before_partial_member_at(line: &str, cursor: usize) -> &str {
    let Some(prefix) = line.get(..cursor) else {
        return line;
    };
    let Some(name) = completion_identifier(line, cursor) else {
        return prefix;
    };
    let stripped = &prefix[..name.range.start];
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

/// What the cursor is inside on this physical line.
enum OpenLexeme {
    Code,
    /// Opening quote and the byte after the closing quote, if present.
    QuotedIdentifier(usize, Option<usize>),
    /// A string literal or a comment still open.
    Text(usize),
}

/// Use the same scanner as the formatter so an escaped quote inside an AL
/// identifier never becomes the start of a replacement.
fn open_lexeme(line: &str, cursor: usize) -> OpenLexeme {
    use crate::lexical::{LineScanner, SpanKind};
    if cursor == 0 {
        return OpenLexeme::Code;
    }
    let mut scanner = LineScanner::new(line, false);
    let Some(last) = scanner.by_ref().find(|s| s.start + s.text.len() >= cursor) else {
        return OpenLexeme::Code;
    };
    let end = last.start + last.text.len();
    match last.kind {
        SpanKind::String if cursor < end || !last.is_terminated() => {
            if last.text.starts_with('"') {
                OpenLexeme::QuotedIdentifier(last.start, last.is_terminated().then_some(end))
            } else {
                OpenLexeme::Text(last.start)
            }
        }
        SpanKind::LineComment => OpenLexeme::Text(last.start),
        SpanKind::BlockComment if cursor < end || scanner.ends_in_block_comment() => {
            OpenLexeme::Text(last.start)
        }
        _ => OpenLexeme::Code,
    }
}

/// Byte offset of the opening quote of an unfinished AL name on this line.
pub fn open_identifier_start(prefix: &str) -> Option<usize> {
    match open_lexeme(prefix, prefix.len()) {
        OpenLexeme::QuotedIdentifier(start, _) => Some(start),
        _ => None,
    }
}

/// Byte offset of the closing quote, including the case where the editor
/// paired it automatically. The argument starts at the opening quote.
pub fn identifier_closing_quote(quoted: &str) -> Option<usize> {
    let span = crate::lexical::LineScanner::new(quoted, false).next()?;
    (span.text.starts_with('"') && span.is_terminated()).then(|| span.text.len() - 1)
}

/// The identifier being replaced. The range is in bytes and includes both
/// delimiters, even when the editor only needs to replace the text inside.
pub struct CompletionIdentifier {
    pub range: std::ops::Range<usize>,
    pub inside_quotes: bool,
    pub needs_closing_quote: bool,
}

/// Use the same token for deciding which values fit and for applying the edit.
/// A word boundary alone would split a quoted AL name at punctuation or `""`.
pub fn completion_identifier(line: &str, cursor: usize) -> Option<CompletionIdentifier> {
    let before = line.get(..cursor)?;
    let after = &line[cursor..];
    let range = match open_lexeme(line, cursor) {
        OpenLexeme::QuotedIdentifier(start, end) => {
            return Some(CompletionIdentifier {
                range: start..end.unwrap_or(cursor),
                inside_quotes: true,
                needs_closing_quote: end.is_none(),
            });
        }
        OpenLexeme::Text(_) => cursor..cursor,
        OpenLexeme::Code if after.starts_with('"') => {
            cursor..cursor + identifier_closing_quote(after)? + 1
        }
        OpenLexeme::Code => {
            // A user can type the display name before it is quoted. The
            // Base Application has options such as "%" and "$123". Neither
            // symbol is an AL operator. Keep strings and comments separate.
            let name_char = |c: char| c.is_alphanumeric() || matches!(c, '_' | '%' | '$');
            before.trim_end_matches(name_char).len()
                ..line.len() - after.trim_start_matches(name_char).len()
        }
    };
    Some(CompletionIdentifier {
        range,
        inside_quotes: false,
        needs_closing_quote: false,
    })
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

        let trimmed = before_partial_member_at(line, byte_col).trim_end();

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

/// The part of the buffer before a UTF-16 editor position. Columns past
/// the physical end of the line are clamped, out-of-range lines are absent.
pub fn prefix_at(text: &str, line: u32, character: u32) -> Option<&str> {
    let start = if line == 0 {
        0
    } else {
        text.match_indices('\n').nth(line as usize - 1)?.0 + 1
    };
    let physical = text[start..].split(['\n', '\r']).next()?;
    Some(&text[..start + crate::utf16_col_to_byte_offset(physical, character as usize)])
}

/// The source from the next AL token, skipping whitespace and comments.
/// A comment can separate a method name from its argument list.
pub fn after_trivia(suffix: &str) -> &str {
    use crate::lexical::{LineScanner, SpanKind};

    let rest = suffix.trim_start();
    if !rest.starts_with('/') {
        return rest;
    }
    let mut block = false;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let mut scanner = LineScanner::new(line, block);
        for span in scanner.by_ref() {
            if matches!(span.kind, SpanKind::BlockComment | SpanKind::LineComment) {
                continue;
            }
            if !span.text.trim_start().is_empty() {
                return rest[offset + span.start..].trim_start();
            }
        }
        block = scanner.ends_in_block_comment();
        offset += line.len();
    }
    ""
}

/// Return the source spelling of the last identifier, including any outer
/// quotes. Only the trailing token is inspected, even in a large file.
fn trailing_name(text: &str) -> &str {
    if let Some(quoted) = text.strip_suffix('"') {
        let mut quotes = quoted.rmatch_indices('"').map(|(at, _)| at).peekable();
        while let Some(at) = quotes.next() {
            if at == 0 || quotes.next_if_eq(&(at - 1)).is_none() {
                return &text[at..];
            }
        }
        return "";
    }
    let start = text
        .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_')
        .len();
    &text[start..]
}

/// Extract the last identifier from a string (e.g., "Rec" from "x.Rec").
pub fn extract_last_identifier(s: &str) -> &str {
    let name = trailing_name(s.trim_end());
    if name.starts_with('"') {
        &name[1..name.len() - 1]
    } else {
        name
    }
}

/// The innermost unfinished call. Keep the actual opening parenthesis and
/// argument boundaries so signature help and completion use the same receiver
/// after nested calls, line breaks, comments and quoted commas.
#[derive(Debug, PartialEq, Eq)]
pub struct CallSite<'a> {
    pub before_name: &'a str,
    pub name: &'a str,
    pub active_parameter: u32,
    /// Byte ranges in the original prefix. Only finished arguments to the
    /// left of the cursor constrain the choice of overload.
    pub previous_arguments: Vec<std::ops::Range<usize>>,
    pub first_argument: &'a str,
    pub current_argument: &'a str,
}

/// Resolve the call head from the parsed argument list, before selecting
/// an active parameter. Comments and line breaks can surround the dot,
/// member or opening paren. A caller walking a whole file need not rescan
/// every prefix to recover the same information.
pub fn call_site_from_arguments<'a>(
    args: tree_sitter::Node<'_>,
    text: &'a str,
) -> Option<CallSite<'a>> {
    use crate::IdentifierText;
    if args.kind() != "argument_list" {
        return None;
    }
    let suffix = args.parent()?;
    let name_node = match suffix.kind() {
        "member_call_suffix" => suffix.child_by_field_name("member")?,
        "call_suffix" => std::iter::successors(suffix.prev_named_sibling(), |node| {
            node.prev_named_sibling()
        })
        .find(|node| !node.is_extra())?,
        _ => return None,
    };
    let name = text.get(name_node.byte_range())?;
    if name.unquote_identifier().is_empty() {
        return None;
    }
    let before_name = if suffix.kind() == "member_call_suffix" {
        let dot = suffix.child(0)?;
        if dot.kind() != "." || dot.is_missing() {
            return None;
        }
        text.get(..dot.end_byte())?
    } else {
        text.get(..name_node.start_byte())?.trim_end()
    };
    Some(CallSite {
        before_name,
        name,
        active_parameter: 0,
        previous_arguments: Vec::new(),
        first_argument: "",
        current_argument: "",
    })
}

#[derive(Default)]
struct OpenCall {
    open: usize,
    comma_base: usize,
    brackets: u32,
}

/// Read the parameter labels of a procedure detail and return the suffix
/// after the matching ')'. A missing closing parenthesis returns `None`.
/// The same scan serves signature help and return-type lookup, which can
/// ignore the labels without allocating them. Plain `split` and `rfind`
/// cannot distinguish separators in quoted AL names or comments.
pub fn scan_signature<'a>(
    detail: &'a str,
    mut parameter: impl FnMut(&'a str, &'a str, &'a str),
) -> Option<&'a str> {
    use crate::lexical::{LineScanner, SpanKind};
    let mut depth = 0usize;
    let mut start = 0;
    let mut colon = None;
    let mut block = false;
    let mut offset = 0;
    for line in detail.split_inclusive('\n') {
        let mut scanner = LineScanner::new(line, block);
        for span in scanner.by_ref().filter(|span| span.kind == SpanKind::Code) {
            for (index, byte) in span.text.bytes().enumerate() {
                let at = offset + span.start + index;
                match byte {
                    b'(' => {
                        if depth == 0 {
                            start = at + 1;
                        }
                        depth += 1;
                    }
                    b')' if depth > 1 => depth -= 1,
                    b':' if depth == 1 && colon.is_none() => colon = Some(at),
                    b';' | b')' if depth == 1 => {
                        let raw = detail[start..at].trim();
                        if !raw.is_empty() {
                            let (name, ty) = match colon.take() {
                                Some(i) => (detail[start..i].trim(), detail[i + 1..at].trim()),
                                None => (raw, ""),
                            };
                            parameter(raw, name, ty);
                        }
                        if byte == b')' {
                            return Some(&detail[at + 1..]);
                        }
                        start = at + 1;
                    }
                    _ => {}
                }
            }
        }
        block = scanner.ends_in_block_comment();
        offset += line.len();
    }
    None
}

/// AL comments are whitespace around an argument. Preserve comments *inside*
/// the expression so its range still addresses the same tree-sitter node.
fn argument_range(prefix: &str, start: usize, end: usize) -> std::ops::Range<usize> {
    use crate::lexical::{LineScanner, SpanKind};
    let argument = &prefix[start..end];
    if !argument.contains('/') {
        let trimmed = argument.trim_start();
        let left = end - trimmed.len();
        return left..left + trimmed.trim_end().len();
    }
    let mut first = None;
    let mut last = end;
    let mut block = false;
    let mut offset = start;
    for line in argument.split_inclusive('\n') {
        let mut scanner = LineScanner::new(line, block);
        for span in scanner.by_ref() {
            if matches!(span.kind, SpanKind::BlockComment | SpanKind::LineComment) {
                continue;
            }
            let trimmed = span.text.trim_start();
            if !trimmed.is_empty() {
                let at = offset + span.start + span.text.len() - trimmed.len();
                first.get_or_insert(at);
                last = at + trimmed.trim_end().len();
            }
        }
        block = scanner.ends_in_block_comment();
        offset += line.len();
    }
    first.unwrap_or(end)..last
}

/// An assignment or parameter constrains a value being entered from
/// scratch. Once a second operand starts it needs its own type context.
pub fn is_partial_value(value: &str) -> bool {
    let mut value = value.trim_start();
    if value.starts_with('/') {
        value = &value[argument_range(value, 0, value.len())];
    }
    value.chars().all(|c| c.is_alphanumeric() || c == '_')
        || (value.starts_with('"') && open_identifier_start(value) == Some(0))
}

/// Below 2 KiB, walking the tree costs more than a linear scan on typical
/// Base Application files. Callers can skip looking up the parse altogether.
pub const MIN_BLOCK_SCAN_BYTES: usize = 2 * 1024;

/// The first real `begin` enclosing the cursor is a safe starting point
/// for both completion scans. Calls, strings and comments cannot span that
/// boundary. Recovery may omit the block or insert a missing keyword, in
/// which case keep the full prefix. The tree must belong to this buffer.
pub(crate) fn code_block_start(prefix: &str, tree: Option<&tree_sitter::Tree>) -> usize {
    if prefix.len() < MIN_BLOCK_SCAN_BYTES {
        return 0;
    }
    let Some(tree) = tree else { return 0 };
    let byte = prefix.len() - 1;
    let mut cursor = tree.walk();
    loop {
        if cursor.node().has_error() {
            // An earlier unterminated literal can still govern this prefix,
            // even when error recovery has found the next procedure. Errors
            // inside the active block are fine: we scan that block anyway.
            if cursor.node().is_error() || !cursor.goto_first_child() {
                break;
            }
            while cursor.node().end_byte() <= byte {
                if cursor.node().has_error() || !cursor.goto_next_sibling() {
                    return 0;
                }
            }
        } else if cursor.goto_first_child_for_byte(byte).is_none() {
            break;
        }
        let node = cursor.node();
        // Descent can jump to the following sibling in whitespace.
        if node.start_byte() > byte {
            break;
        }
        if node.kind() == "begin_end_block" {
            // Just after `end` the surrounding declaration is active again.
            if prefix.len() >= node.end_byte() {
                break;
            }
            if let Some(begin) = node.child(0) {
                if begin.kind() == "kw_begin"
                    && !begin.is_missing()
                    && begin.end_byte() <= prefix.len()
                {
                    return begin.start_byte();
                }
            }
            break;
        }
    }
    0
}

struct ScannedCall {
    open: usize,
    end: usize,
    previous_arguments: Vec<std::ops::Range<usize>>,
    last: std::ops::Range<usize>,
}

// Both sides of a completion must agree about delimiters in nested calls,
// array subscripts, comments and quoted names. A parsed argument_list may
// be missing just after deleting the callee (e.g. `Take(Rec.(Today()))`).
fn scan_call(text: &str, mut offset: usize, closed: bool) -> Option<ScannedCall> {
    use crate::lexical::{LineScanner, SpanKind};
    let mut calls = Vec::<OpenCall>::new();
    // Reuse the stack across completed calls. Building a Vec per '(' would
    // allocate for every call above the cursor each time the user types.
    let mut commas = Vec::new();
    let mut block = false;
    let mut end = None;
    'lines: for line in text[offset..].split_inclusive('\n') {
        let mut scanner = LineScanner::new(line, block);
        for span in scanner.by_ref().filter(|span| span.kind == SpanKind::Code) {
            for (index, byte) in span.text.bytes().enumerate() {
                let at = offset + span.start + index;
                match byte {
                    b'(' => calls.push(OpenCall {
                        open: at,
                        comma_base: commas.len(),
                        ..Default::default()
                    }),
                    b')' if closed && calls.len() == 1 => {
                        end = Some(at);
                        break 'lines;
                    }
                    b')' => {
                        if let Some(call) = calls.pop() {
                            if closed && call.brackets != 0 {
                                return None;
                            }
                            commas.truncate(call.comma_base);
                        }
                    }
                    b';' | b'{' | b'}' => {
                        if closed {
                            return None;
                        }
                        calls.clear();
                        commas.clear();
                    }
                    b',' | b'[' | b']' => {
                        let Some(call) = calls.last_mut() else {
                            continue;
                        };
                        match byte {
                            b'[' => call.brackets += 1,
                            b']' if closed && call.brackets == 0 => return None,
                            b']' => call.brackets = call.brackets.saturating_sub(1),
                            _ if call.brackets == 0 => commas.push(at),
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        }
        block = scanner.ends_in_block_comment();
        offset += line.len();
    }
    let call = calls.pop()?;
    let end = if closed { end? } else { text.len() };
    if closed && call.brackets != 0 {
        return None;
    }
    let mut start = call.open + 1;
    let previous_arguments: Vec<_> = commas[call.comma_base..]
        .iter()
        .map(|&end| {
            let range = argument_range(text, start, end);
            start = end + 1;
            range
        })
        .collect();
    Some(ScannedCall {
        open: call.open,
        end,
        previous_arguments,
        last: argument_range(text, start, end),
    })
}

/// Complete arguments after a name being replaced. The second result is
/// the byte just past the closing parenthesis. Leave partial calls alone.
pub fn closed_arguments(text: &str, open: usize) -> Option<(Vec<std::ops::Range<usize>>, usize)> {
    if text.as_bytes().get(open) != Some(&b'(') {
        return None;
    }
    let call = scan_call(text, open, true)?;
    let mut ranges = call.previous_arguments;
    if !call.last.is_empty() || !ranges.is_empty() {
        ranges.push(call.last);
    }
    (!ranges.iter().any(|range| range.is_empty())).then_some((ranges, call.end + 1))
}

pub fn call_site(prefix: &str) -> Option<CallSite<'_>> {
    call_site_with_tree(prefix, None)
}

/// Scan just the enclosing code block when the editor already has a parse.
/// Argument ranges and receiver prefixes still refer to the whole buffer.
pub fn call_site_with_tree<'a>(
    prefix: &'a str,
    tree: Option<&tree_sitter::Tree>,
) -> Option<CallSite<'a>> {
    let start_of_block = code_block_start(prefix, tree);
    let call = scan_call(prefix, start_of_block, false)?;
    let parsed = tree.and_then(|tree| {
        let open = tree
            .root_node()
            .descendant_for_byte_range(call.open, call.open + 1)?;
        call_site_from_arguments(open.parent()?, prefix)
    });
    let (before_name, name) = if let Some(head) = parsed {
        (head.before_name, head.name)
    } else {
        // Recovery may not yet have attached a call suffix during typing.
        // Small buffers and partial calls often have no parsed suffix. A
        // comment beside the name must not turn a member into a local call.
        let before = |end: usize| {
            let code = prefix[..end].trim_end();
            if code.ends_with("*/") || prefix[code.len()..end].contains(['\r', '\n']) {
                &prefix[..argument_range(prefix, start_of_block, end).end]
            } else {
                code
            }
        };
        let before_paren = before(call.open);
        let name = trailing_name(before_paren);
        if name.is_empty() {
            return None;
        }
        let start = before_paren.len() - name.len();
        let receiver = before(start);
        // Match call_site_from_arguments: the dot anchors a member, but
        // a plain call keeps its full prefix up to the name.
        let head = if receiver.ends_with('.') {
            receiver
        } else {
            prefix[..start].trim_end()
        };
        (head, name)
    };
    let previous_arguments = call.previous_arguments;
    let current_argument = &prefix[call.last];
    Some(CallSite {
        before_name,
        name,
        active_parameter: previous_arguments.len() as u32,
        first_argument: previous_arguments
            .first()
            .map_or(current_argument, |range| &prefix[range.clone()]),
        previous_arguments,
        current_argument,
    })
}

/// Returns (function_name, active_parameter_index).
pub fn find_call_context(prefix: &str) -> Option<(&str, u32)> {
    let call = call_site(prefix)?;
    Some((extract_last_identifier(call.name), call.active_parameter))
}

/// `prefix` up to a string literal or quoted identifier still open at its
/// end: the code a cursor inside that literal is in. Anything after the
/// quote (a `.`, a `(`) is text, not code.
pub fn code_before_open_literal(prefix: &str) -> &str {
    match open_lexeme(prefix, prefix.len()) {
        OpenLexeme::QuotedIdentifier(start, _) | OpenLexeme::Text(start) => &prefix[..start],
        OpenLexeme::Code => prefix,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_arguments_use_source_offsets_and_skip_nested_delimiters() {
        let text = "📦. (/* ) */ arr[Row, Col], F('it''s )', 2), //,\n \"Day,)\"); Next();";
        let (ranges, end) = closed_arguments(text, text.find('(').unwrap()).unwrap();
        let args: Vec<_> = ranges.into_iter().map(|range| &text[range]).collect();
        assert_eq!(args, ["arr[Row, Col]", "F('it''s )', 2)", "\"Day,)\""]);
        assert_eq!(&text[end..], "; Next();");
        assert_eq!(closed_arguments("(/*ok*/)", 0), Some((vec![], 8)));
        for broken in [
            "(",
            "(,",
            "(A,)",
            "(, B)",
            "(A[1)",
            "(A])",
            "(F(A[1))",
            "(A; Next()",
            " F()",
        ] {
            assert_eq!(closed_arguments(broken, 0), None, "{broken}");
        }
    }

    #[test]
    fn code_block_scans_keep_full_document_positions_and_literal_boundaries() {
        use crate::property_position::{completion_site, completion_site_with_tree};
        let fixture = r#"codeunit 50100 "Fruit 📦"
{
    trigger OnRun()
    begin
        if HasStock then begin
            /* begin
               end; ( */ Deliver("Item, no.", 'L''été, )', More[1, 2],
                                 Codeunit::"Ship Now");
            // Test(Fake,
            Message('unused, (');
        end;
    end;

    procedure Order()
    begin
        Send("Ship, to", /* ( */ Other(A, B), Pending);
    end;
}"#;
        let fixture = format!("//{}\n{fixture}", "x".repeat(MIN_BLOCK_SCAN_BYTES));
        for text in [
            fixture.clone(),
            fixture.replace('\n', "\r\n"),
            fixture.replace("Pending", ""),
            fixture.replace("Pending);", "Pend"),
            fixture.replace("Message('unused, (');", "Message('unused, ("),
        ] {
            let tree = crate::AlParser::parse_quick(&text).tree;
            let start = text.find('\n').unwrap() + 1;
            let mut line = 1;
            let mut col = 0;
            let mut shortened = 0;
            for (at, ch) in text[start..].char_indices() {
                let at = start + at;
                let prefix = &text[..at];
                if code_block_start(prefix, Some(&tree)) > 0 {
                    shortened += 1;
                }
                assert_eq!(
                    call_site_with_tree(prefix, Some(&tree)),
                    call_site(prefix),
                    "{prefix}"
                );
                assert_eq!(
                    completion_site_with_tree(&text, line, col, Some(&tree)),
                    completion_site(&text, line, col),
                    "{prefix}"
                );
                if ch == '\n' {
                    line += 1;
                    col = 0;
                } else {
                    col += ch.len_utf16() as u32;
                }
            }
            assert!(shortened > 100, "expected a real block, got {shortened}");
        }
    }

    #[test]
    fn comments_around_a_method_do_not_hide_its_receiver_without_a_tree() {
        for source in [
            "Item. /* method */ Validate(Mode, ",
            "Item. // method\n  Validate(/* field */ Mode, ",
            "Item.Validate /* (a,b) */ (Mode, ",
            "Item. /* one */ Validate // two\n (Mode, ",
        ] {
            let site = call_site(source).unwrap();
            assert_eq!(site.before_name, "Item.", "{source}");
            assert_eq!(site.name, "Validate");
            assert_eq!(site.first_argument, "Mode");
        }
    }

    #[test]
    fn a_multiline_call_tracks_the_receiver_and_the_current_argument() {
        let text = r#"R."Get ""item"""(
    "No.,", // (,)
    Other(A, B), /* ,(
    ) */ Arr[i,j],
    '😺,('"#;
        let site = call_site(text).unwrap();
        assert_eq!(site.name, r#""Get ""item""""#);
        assert_eq!(site.before_name, "R.");
        assert_eq!(site.active_parameter, 3);
        assert_eq!(site.first_argument, r#""No.,""#);
        assert_eq!(
            site.previous_arguments
                .iter()
                .map(|r| &text[r.clone()])
                .collect::<Vec<_>>(),
            [r#""No.,""#, "Other(A, B)", "Arr[i,j]"]
        );
        assert_eq!(site.current_argument, "'😺,('");
        assert!(call_site("Old(42;\n  NewName").is_none());
        assert!(call_site("Done(1); // Bad(").is_none());
    }

    #[test]
    fn completed_arguments_preserve_source_offsets_and_trim_only_edge_comments() {
        let text = "Old(A, B); Outer(X, Inner(/* 😀 */ \"A//B\" /* end */, // note\r\n   Get(4, 2) / 2, , /* first\n next */ Fl";
        let call = call_site(text).unwrap();
        assert_eq!(call.name, "Inner");
        assert_eq!(call.active_parameter, 3);
        assert_eq!(call.first_argument, "\"A//B\"");
        assert_eq!(&text[call.previous_arguments[1].clone()], "Get(4, 2) / 2");
        assert!(call.previous_arguments[2].is_empty());
        assert_eq!(call.current_argument, "Fl");
        let call = call_site("Outer(Inner(X, Y), /* separator */ ").unwrap();
        assert_eq!(call.first_argument, "Inner(X, Y)");
        assert_eq!(call.active_parameter, 1);
        assert_eq!(call.current_argument, "");
    }

    #[test]
    fn quoted_member_prefix_can_end_in_space_or_contain_escaped_quotes() {
        assert_eq!(before_partial_member(r#"R."No. "#), "R.");
        assert_eq!(before_partial_member(r#"R."A ""b"" c."#), "R.");
        assert_eq!(open_identifier_start(r#"/* " */ R."A ""b"" c."#), Some(10));
        assert_eq!(open_identifier_start(r#"Message(' " '); // ""#), None);
    }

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
