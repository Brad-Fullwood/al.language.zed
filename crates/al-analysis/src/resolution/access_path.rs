//! From a cursor position to the receiver and member it names.
//!
//! Two paths reach the same answer. The tree path walks the parsed member
//! access node. The text path scans the raw line, which is what an incomplete
//! edit or a flat token list can leave behind.

use tree_sitter::Tree;

use crate::queries::Position;

use super::{utf16_col_to_byte_offset, AccessKind, AccessPath};

pub(crate) fn access_path_at(tree: &Tree, text: &str, position: Position) -> Option<AccessPath> {
    let node = al_syntax::find_node_at_position(tree, text, position.into())?;
    access_path_at_node(node, text, position)
}

pub(crate) fn access_path_at_node(
    node: tree_sitter::Node<'_>,
    text: &str,
    position: Position,
) -> Option<AccessPath> {
    if matches!(
        node.kind(),
        "comment" | "string" | "verbatim_string" | "inactive_code"
    ) {
        return None;
    }

    // The parser gives the entire member, including spaces and doubled
    // quotes, for every position inside a quoted identifier.
    let name = al_syntax::binding::outermost_name(node);
    if let Some(receiver) = member_receiver(name, text) {
        return Some(AccessPath {
            receiver: receiver.to_string(),
            member: al_syntax::node_text_clean(name, text.as_bytes())?,
            kind: if name.parent()?.kind().starts_with("scope") {
                AccessKind::Scope
            } else {
                AccessKind::Member
            },
        });
    }
    // The parser already measured this line's start. Use it when binding
    // hundreds of identifiers on the same tree, instead of finding the
    // cursor's line again from the start of the file each time.
    let point = node.start_position();
    if point.row == position.line as usize {
        let start = node.start_byte().checked_sub(point.column)?;
        access_path_from_text(
            text.get(start..)?,
            Position {
                line: 0,
                ..position
            },
        )
    } else {
        access_path_from_text(text, position)
    }
}

/// A comment can separate an access from its receiver or its member.
/// The binding cache needs the same receiver that navigation uses.
pub(crate) fn member_receiver<'a>(name: tree_sitter::Node, text: &'a str) -> Option<&'a str> {
    let suffix = name.parent()?;
    if suffix.kind() == "parenthesized_block" {
        let source = al_syntax::binding::section_source(suffix.parent()?, text.as_bytes())?;
        if source.member == name {
            return source.receiver?.utf8_text(text.as_bytes()).ok();
        }
        return None;
    }
    Receiver::before_member(name)?.text(text)
}

/// The part of a postfix expression to the left of a member operator.
/// A completed call also contains the member itself and possibly later
/// suffixes. Never use those to decide what the receiver returns.
#[derive(Clone, Copy)]
pub(crate) struct Receiver<'tree> {
    pub postfix: tree_sitter::Node<'tree>,
    pub end: usize,
}

impl<'tree> Receiver<'tree> {
    pub(crate) fn before_member(name: tree_sitter::Node<'tree>) -> Option<Self> {
        if !al_syntax::binding::is_member_access(name) {
            return None;
        }
        Self::before_suffix(name.parent()?)
    }

    fn before_suffix(suffix: tree_sitter::Node<'tree>) -> Option<Self> {
        let postfix = suffix.parent()?;
        if postfix.kind() != "postfix_expression" {
            return None;
        }
        let receiver =
            std::iter::successors(suffix.prev_named_sibling(), |n| n.prev_named_sibling())
                .find(|n| n.kind() != "comment")?;
        // With consecutive unfinished statements, tree-sitter can attach
        // the next line's receiver to the previous line's broken member
        // (e.g. `Cust.Na\nCust."Na`). Let the line-local scanner recover it.
        if receiver.kind() == "member_suffix"
            && receiver.has_error()
            && receiver.start_position().row != receiver.end_position().row
        {
            return None;
        }
        Some(Self {
            postfix,
            end: receiver.end_byte(),
        })
    }

    pub(crate) fn text<'a>(&self, text: &'a str) -> Option<&'a str> {
        text.get(self.postfix.start_byte()..self.end)
    }

    /// A dot without a member is often an ERROR sibling of a perfectly
    /// parsed expression. Anchor the lookup to its last token instead
    /// of interpreting any parentheses or dots inside strings as code.
    pub(crate) fn before_dot(tree: &'tree Tree, text: &str, end: usize) -> Option<Self> {
        let dot = end.checked_sub(1)?;
        let root = tree.root_node();
        let token = root.descendant_for_byte_range(dot, end)?;
        let parent = token.parent()?;
        if matches!(parent.kind(), "member_call_suffix" | "member_suffix") {
            return Self::before_suffix(parent);
        }
        if token.start_byte() != dot || token.end_byte() != end || token.kind() != "." {
            return None;
        }
        Self::ending_at(tree, text.get(..dot)?).map(|(receiver, _)| receiver)
    }

    /// The same postfix may include the value being edited after a scope
    /// operator, or end just before a stray dot or assignment. Stop at the
    /// last *part* preceding the operator in all three cases.
    fn ending_at(tree: &'tree Tree, prefix: &str) -> Option<(Self, tree_sitter::Node<'tree>)> {
        let root = tree.root_node();
        let mut before = prefix.trim_end();
        loop {
            let last = before.len();
            let node = root.named_descendant_for_byte_range(last.checked_sub(1)?, last)?;
            if node.kind() == "comment" {
                before = before.get(..node.start_byte())?.trim_end();
                continue;
            }
            let part = std::iter::successors(Some(node), |n| n.parent())
                .take_while(|n| n.end_byte() == last)
                .find(|n| n.parent().is_some_and(|p| p.kind() == "postfix_expression"))?;
            return Some((
                Self {
                    postfix: part.parent()?,
                    end: last,
                },
                part,
            ));
        }
    }
}

/// Use the resolver's line offsets instead of walking all preceding lines
/// again for a dot near the end of a large object.
pub(crate) fn completion_receiver<'a>(
    tree: &'a Tree,
    text: &str,
    position: Position,
    resolver: &al_syntax::TypeResolver<'_>,
) -> Option<Receiver<'a>> {
    let prefix = completion_operator(text, position, resolver)?;
    prefix.strip_suffix('.')?;
    Receiver::before_dot(tree, text, prefix.len())
}

/// Retain the start of the file so a partial name after the operator can
/// be mapped back to the syntax tree, even when its final token is missing.
pub(crate) fn completion_operator<'a>(
    text: &'a str,
    position: Position,
    resolver: &al_syntax::TypeResolver<'_>,
) -> Option<&'a str> {
    let lines = resolver.line_index();
    let row = position.line as usize;
    let line = lines.line(row);
    let byte = utf16_col_to_byte_offset(line, position.character as usize);
    let prefix = al_syntax::context::before_partial_member_at(line, byte).trim_end();
    text.get(..lines.line_start(row)? + prefix.len())
}

pub(crate) fn receiver_chain_before(
    text: &str,
    position: Position,
) -> Option<(String, AccessKind)> {
    let line = text.lines().nth(position.line as usize)?;
    let byte_off = utf16_col_to_byte_offset(line, position.character as usize);
    let trimmed = al_syntax::context::before_partial_member_at(line, byte_off).trim_end();

    receiver_before_operator(trimmed)
}

/// A prefix ending in the actual access operator, with the partial method
/// name already stripped. The receiver itself can end in a call.
pub(crate) fn receiver_before_operator(prefix: &str) -> Option<(String, AccessKind)> {
    let trimmed = prefix.trim_end();
    let (kind, start, token_end) = previous_access_part(trimmed, trimmed.len())?;
    let mut left_cursor = start;
    let mut receiver_start = start;
    while let Some((_, prev_start, _)) = previous_access_part(trimmed, left_cursor) {
        receiver_start = prev_start;
        left_cursor = prev_start;
    }

    let receiver = trimmed[receiver_start..token_end].trim().to_string();
    tracing::debug!(receiver = %receiver, kind = ?kind, "receiver_chain_before: detected");
    Some((receiver, kind))
}

/// Keep the file prefix so we can bind the target once the tree is available.
pub(crate) fn before_assignment(prefix: &str) -> Option<&str> {
    let (before, value) = prefix.rsplit_once(":=")?;
    al_syntax::context::is_partial_value(value).then_some(before)
}

#[derive(Clone, Copy)]
pub(crate) struct ValuePath<'a> {
    pub text: &'a str,
    pub start: usize,
    pub chain: Option<Receiver<'a>>,
}

/// Left side of an assignment or scope operator. The text scanner alone would reduce
/// Rows[Choose()].Status to Status, possibly a different local variable.
pub(crate) fn value_path<'a>(tree: &'a Tree, prefix: &'a str) -> Option<ValuePath<'a>> {
    let mut before = prefix.trim_end();
    if let Some((receiver, part)) = Receiver::ending_at(tree, before) {
        if matches!(part.kind(), "member_suffix" | "index_suffix") {
            return Some(ValuePath {
                text: receiver.text(before)?,
                start: receiver.postfix.start_byte(),
                chain: Some(receiver),
            });
        }
        before = before.get(..receiver.end)?;
    }
    // A bare name, an enum qualifier or a flat recovery tree.
    let line = before.lines().next_back()?;
    let (mut start, end) = token_span_ending_at(line, line.len())?;
    while let Some((_, previous, _)) = previous_access_part(line, start) {
        start = previous;
    }
    Some(ValuePath {
        text: &line[start..end],
        start: before.len() - line.len() + start,
        chain: None,
    })
}

fn access_path_from_text(text: &str, position: Position) -> Option<AccessPath> {
    let line = text.lines().nth(position.line as usize)?;
    let column = utf16_col_to_byte_offset(line, position.character as usize);
    let (start, end) =
        token_span_at(line, column).or_else(|| token_span_ending_at(line, column))?;
    let (kind, mut receiver_start, receiver_end) = previous_access_part(line, start)?;
    while let Some((_, previous, _)) = previous_access_part(line, receiver_start) {
        receiver_start = previous;
    }
    Some(AccessPath {
        receiver: line[receiver_start..receiver_end].trim().to_string(),
        member: al_syntax::clean_identifier_text(&line[start..end])?,
        kind,
    })
}

fn previous_access_part(line: &str, current_start: usize) -> Option<(AccessKind, usize, usize)> {
    if current_start == 0 {
        return None;
    }

    let bytes = line.as_bytes();
    let (kind, prev_end) = if bytes.get(current_start.wrapping_sub(1)) == Some(&b'.') {
        (AccessKind::Member, current_start - 1)
    } else if current_start >= 2 && &bytes[current_start - 2..current_start] == b"::" {
        (AccessKind::Scope, current_start - 2)
    } else {
        return None;
    };

    // `Token.AsValue().AsText`: the part before the `.` is a call, so step
    // back over its argument list to the name.
    if kind == AccessKind::Member && bytes.get(prev_end.wrapping_sub(1)) == Some(&b')') {
        let mut depth = 0usize;
        let mut open = None;
        for index in (0..prev_end).rev() {
            match bytes[index] {
                b')' => depth += 1,
                b'(' => {
                    depth -= 1;
                    if depth == 0 {
                        open = Some(index);
                        break;
                    }
                }
                _ => {}
            }
        }
        let (prev_start, _) = token_span_ending_at(line, open?)?;
        return Some((kind, prev_start, prev_end));
    }
    let (prev_start, _) = token_span_ending_at(line, prev_end)?;
    Some((kind, prev_start, prev_end))
}

fn token_span_at(line: &str, idx: usize) -> Option<(usize, usize)> {
    let bytes = line.as_bytes();
    let ch = *bytes.get(idx)?;
    if let Some(span) = quoted_span_at(line, idx) {
        return Some(span);
    }
    if !is_identifier_char(ch) {
        return None;
    }

    let mut start = idx;
    while start > 0 && is_identifier_char(bytes[start - 1]) {
        start -= 1;
    }

    let mut end = idx + 1;
    while end < bytes.len() && is_identifier_char(bytes[end]) {
        end += 1;
    }

    Some((start, end))
}

fn token_span_ending_at(line: &str, end: usize) -> Option<(usize, usize)> {
    if end == 0 {
        return None;
    }

    let idx = end - 1;
    token_span_at(line, idx).filter(|(_, token_end)| *token_end == end)
}

/// Flat grammar blocks and incomplete edits do not always have a member
/// suffix. A doubled quote inside an AL identifier is one literal quote.
fn quoted_span_at(line: &str, idx: usize) -> Option<(usize, usize)> {
    let mut quotes = line.match_indices('"').map(|(at, _)| at).peekable();
    while let Some(start) = quotes.next() {
        if start > idx {
            break;
        }
        while let Some(end) = quotes.next() {
            if quotes.next_if_eq(&(end + 1)).is_some() {
                continue;
            }
            if idx <= end {
                return Some((start, end + 1));
            }
            break;
        }
    }
    None
}

fn is_identifier_char(ch: u8) -> bool {
    ch.is_ascii_alphanumeric() || ch == b'_' || ch >= 0x80
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_syntax::AlParser;

    #[test]
    fn the_text_fallback_keeps_doubled_quotes_across_the_whole_token() {
        let source = r#"Q."Say ""Yes"""()"#;
        for character in 2..15 {
            let path = access_path_from_text(source, Position { line: 0, character }).unwrap();
            assert_eq!(path.receiver, "Q");
            assert_eq!(path.member, r#"Say "Yes""#);
        }
    }

    #[test]
    fn access_path_detects_flat_member_chain() {
        let source = r#"report 1 Test
{
    trigger OnPreReport()
    begin
        this.APIHelper.SchedulePost(StagingRec);
    end;
}"#;
        let mut parser = AlParser::new();
        let result = parser.parse(source);

        let api_helper = access_path_at(
            &result.tree,
            source,
            Position {
                line: 4,
                character: 13,
            },
        )
        .expect("member access on APIHelper");
        assert_eq!(api_helper.receiver, "this");
        assert_eq!(api_helper.member, "APIHelper");
        assert_eq!(api_helper.kind, AccessKind::Member);

        let schedule_post = access_path_at(
            &result.tree,
            source,
            Position {
                line: 4,
                character: 23,
            },
        )
        .expect("member access on SchedulePost");
        assert_eq!(schedule_post.receiver, "this.APIHelper");
        assert_eq!(schedule_post.member, "SchedulePost");
        assert_eq!(schedule_post.kind, AccessKind::Member);
    }

    #[test]
    fn access_path_detects_scope_chain() {
        let source = r#"codeunit 1 Test
{
    procedure Run()
    begin
        if Staging.Status = Staging.Status::Posting then;
    end;
}"#;
        let mut parser = AlParser::new();
        let result = parser.parse(source);

        let posting = access_path_at(
            &result.tree,
            source,
            Position {
                line: 4,
                character: 44,
            },
        )
        .expect("scope access on Posting");
        assert_eq!(posting.receiver, "Staging.Status");
        assert_eq!(posting.member, "Posting");
        assert_eq!(posting.kind, AccessKind::Scope);
    }

    #[test]
    fn receiver_chain_before_trailing_dot_ignores_outer_syntax() {
        let source = "field(status; this.)";
        let (receiver, kind) = receiver_chain_before(
            source,
            Position {
                line: 0,
                character: source.len() as u32 - 1,
            },
        )
        .expect("receiver before trailing dot");
        assert_eq!(receiver, "this");
        assert_eq!(kind, AccessKind::Member);
    }

    #[test]
    fn utf16_col_to_byte_offset_ascii_only() {
        let line = "Hello.World";
        // All ASCII: UTF-16 col == byte offset.
        assert_eq!(utf16_col_to_byte_offset(line, 5), 5);
        assert_eq!(utf16_col_to_byte_offset(line, 0), 0);
        assert_eq!(utf16_col_to_byte_offset(line, 11), 11);
    }

    #[test]
    fn utf16_col_to_byte_offset_multibyte() {
        // "Ø" is U+00D8: 2 UTF-8 bytes, 1 UTF-16 code unit.
        // "Ønske" → bytes: [0xC3, 0x98, 'n', 's', 'k', 'e']
        //                  byte 0        2    3    4    5
        // UTF-16 cols:        0           1    2    3    4    5
        let line = "Ønske.Foo";
        assert_eq!(utf16_col_to_byte_offset(line, 0), 0); // start of 'Ø'
        assert_eq!(utf16_col_to_byte_offset(line, 1), 2); // 'n' (after 2-byte Ø)
        assert_eq!(utf16_col_to_byte_offset(line, 5), 6); // '.' at byte 6
        assert_eq!(utf16_col_to_byte_offset(line, 6), 7); // 'F' at byte 7
    }

    #[test]
    fn utf16_col_to_byte_offset_past_end_clamps() {
        let line = "abc";
        assert_eq!(utf16_col_to_byte_offset(line, 100), 3);
    }

    #[test]
    fn receiver_chain_before_non_ascii_prefix() {
        // The line starts with a 2-byte UTF-8 character ('ÿ', U+00FF) followed by
        // an ASCII identifier and a trailing dot.
        //
        //   "ÿRec."
        //   bytes:    [0xC3, 0xBF, 'R', 'e', 'c', '.']   (6 bytes)
        //   UTF-16:     0            1    2    3    4   -> utf16_len = 5
        //
        // OLD (buggy) code: prefix = &line[..5] = "ÿRec" (byte 5 is before '.')
        //   trimmed has no trailing '.', returns None  <- wrong
        //
        // NEW (fixed) code: utf16_col_to_byte_offset converts col 5 -> byte 6
        //   prefix = &line[..6] = "ÿRec." -> trimmed ends with '.'
        //   is_identifier_char includes bytes >= 0x80, so the full token "ÿRec"
        //   is extracted as the receiver.
        let source = "ÿRec.";
        let utf16_len: usize = source.chars().map(|c| c.len_utf16()).sum();
        // Sanity: 'ÿ' is 2 UTF-8 bytes but 1 UTF-16 unit, so lengths differ.
        assert_eq!(source.len(), 6, "6 bytes");
        assert_eq!(utf16_len, 5, "5 UTF-16 code units");

        let (receiver, kind) = receiver_chain_before(
            source,
            Position {
                line: 0,
                character: utf16_len as u32,
            },
        )
        .expect("receiver before trailing dot when line has multi-byte prefix");
        assert_eq!(receiver, "ÿRec");
        assert_eq!(kind, AccessKind::Member);
    }

    /// Hovering an identifier inside a comment or a string literal used to
    /// reach the text shortcut, which knows nothing of either, and produced a
    /// member access and a tooltip.
    #[test]
    fn access_path_ignores_comments_and_string_literals() {
        let source = r#"codeunit 50100 "Test"
{
    procedure Run()
    var
        Cust: Record Customer;
    begin
        // Update Cust.Name before posting
        Error('Cust.Name is required');
        Cust.Name := 'X';
    end;
}"#;
        let mut parser = AlParser::new();
        let parsed = parser.parse(source);

        let at = |line: u32, character: u32| {
            access_path_at(&parsed.tree, source, Position { line, character })
        };
        assert!(at(6, 19).is_none(), "comment produced an access path");
        assert!(
            at(7, 20).is_none(),
            "string literal produced an access path"
        );
        let real = at(8, 14).expect("the real member access still resolves");
        assert_eq!(real.receiver, "Cust");
        assert_eq!(real.member, "Name");
    }

    /// A method on a call's result: the receiver is the call expression.
    #[test]
    fn a_member_after_a_call_has_the_call_as_its_receiver() {
        let source = "codeunit 50100 X\n{\n    procedure P()\n    var\n        Token: JsonToken;\n        V: Text;\n    begin\n        V := Token.AsValue().AsText();\n    end;\n}";
        let mut parser = AlParser::new();
        let parsed = parser.parse(source);
        let line = source.lines().nth(7).unwrap();
        let column = line.find("AsText").unwrap() as u32 + 2;
        let path = access_path_at(
            &parsed.tree,
            source,
            Position {
                line: 7,
                character: column,
            },
        )
        .expect("access path");
        assert_eq!(path.receiver, "Token.AsValue()");
        assert_eq!(path.member, "AsText");
    }
}
