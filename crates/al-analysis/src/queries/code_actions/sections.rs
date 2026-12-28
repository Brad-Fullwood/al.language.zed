//! Parsed AL metadata shared by code actions. Keep property ranges, member
//! indentation, identifier escaping and generated names consistent.

use super::{
    doc_region, quote_identifier_value, whole_declaration_range, Position, Range, TextEdit,
};
use al_syntax::identifier_key;
use std::collections::HashSet;
use tree_sitter::Node;

/// The grammar repeats the value field for lists and label modifiers.
/// Never discard a whole assignment on the strength of its first token.
pub(super) fn single_value<'a>(property: tree_sitter::Node<'_>, text: &'a str) -> Option<&'a str> {
    let mut cursor = property.walk();
    if property
        .named_children(&mut cursor)
        .any(|node| node.is_extra())
    {
        return None;
    }
    let mut values = property.children_by_field_name("value", &mut cursor);
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    value.utf8_text(text.as_bytes()).ok()
}

pub(super) fn property_name<'a>(node: Node<'_>, text: &'a str) -> Option<&'a str> {
    node.child_by_field_name("name")?
        .utf8_text(text.as_bytes())
        .ok()
}

pub(super) fn argument(section: Node<'_>, text: &str, index: usize) -> Option<String> {
    let args = section_args(section)?;
    let mut cursor = args.walk();
    let node = args
        .named_children(&mut cursor)
        .filter(|n| !n.is_extra() && n.kind() != "semicolon")
        .nth(index)?;
    al_syntax::node_text_clean(node, text.as_bytes())
}

pub(super) fn section_is(section: tree_sitter::Node<'_>, text: &str, keyword: &str) -> bool {
    section.kind() == "object_section"
        && section
            .child_by_field_name("keyword")
            .and_then(|node| node.utf8_text(text.as_bytes()).ok())
            .is_some_and(|name| name.eq_ignore_ascii_case(keyword))
}

pub(super) fn section_args(section: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    let mut cursor = section.walk();
    let args = section
        .named_children(&mut cursor)
        .find(|n| n.kind() == "parenthesized_block");
    args
}

/// Append generated members inside the exact closing brace, including
/// compact blocks. Tabs in the generated left margin mark relative depth.
pub(super) fn append_members(
    text: &str,
    section: tree_sitter::Node<'_>,
    members: &str,
) -> Option<TextEdit> {
    insert_members(text, section, None, members)
}

/// A metadata section may have to precede another member. Keep the member
/// and any comments attached to it at their original indentation.
pub(super) fn insert_members(
    text: &str,
    section: Node<'_>,
    before_member: Option<Node<'_>>,
    members: &str,
) -> Option<TextEdit> {
    let body = section.child_by_field_name("body")?;
    let close = body.child(body.child_count().checked_sub(1)?)?;
    if close.kind() != "}" || close.is_missing() || members.is_empty() {
        return None;
    }
    let nl = doc_region::line_ending(text);
    let before = &text[close.start_byte() - close.start_position().column..close.start_byte()];
    let own_line = before.trim().is_empty();
    let header =
        &text[section.start_byte() - section.start_position().column..section.start_byte()];
    let base = if own_line {
        before
    } else {
        &header[..header.len() - header.trim_start().len()]
    };
    let mut cursor = body.walk();
    let unit = body
        .named_children(&mut cursor)
        .find_map(|child| {
            let at = child.start_byte();
            let margin = text[at - child.start_position().column..at].strip_prefix(base)?;
            (!margin.is_empty() && margin.trim().is_empty()).then_some(margin)
        })
        .unwrap_or(if base.contains('\t') { "\t" } else { "    " });

    let anchor = before_member.unwrap_or(close);
    let prefix = &text[anchor.start_byte() - anchor.start_position().column..anchor.start_byte()];
    let mut pos: Position = al_syntax::ts_range_to_syntax(&anchor.range(), text.as_bytes())
        .start
        .into();
    let mut new_text = String::new();
    let inline = !prefix.trim().is_empty();
    if !inline {
        pos.character = 0;
    } else {
        new_text.push_str(nl);
    }
    for line in members.lines() {
        let content = line.trim_start_matches('\t');
        new_text.push_str(base);
        for _ in 0..=line.len() - content.len() {
            new_text.push_str(unit);
        }
        new_text.push_str(content);
        new_text.push_str(nl);
    }
    if inline {
        new_text.push_str(base);
        if before_member.is_some() {
            new_text.push_str(unit);
        }
    }
    Some(TextEdit {
        range: Range {
            start: pos,
            end: pos,
        },
        new_text,
    })
}

/// Remove one parsed property and only its own padding. A comment,
/// another property or a closing brace can follow on the same line.
pub(super) fn remove_property(text: &str, property: tree_sitter::Node<'_>) -> TextEdit {
    let mut range = whole_declaration_range(text, property.range());
    if range.end.line as usize == property.end_position().row {
        let suffix = &text[property.end_byte()..];
        range.end.character += (suffix.len() - suffix.trim_start_matches([' ', '\t']).len()) as u32;
    }
    TextEdit {
        range,
        new_text: String::new(),
    }
}

/// The diagnostic annotation fallback only knows a line number. Refactors
/// have an exact brace, including when names and comments contain braces.
pub(super) fn insert_property(
    text: &str,
    body: tree_sitter::Node<'_>,
    property: &str,
) -> Option<TextEdit> {
    let open = body.child(0)?;
    if open.kind() != "{" || open.is_missing() {
        return None;
    }
    // Label modifiers use the destination block's indent and line endings.
    let nl = doc_region::line_ending(text);
    let write_property = |prefix: &str, indent: &str, suffix: &str| {
        let mut output = String::with_capacity(prefix.len() + property.len() + suffix.len());
        output.push_str(prefix);
        let mut lines = property.lines();
        output.push_str(lines.next().unwrap_or_default());
        for line in lines {
            output.push_str(nl);
            output.push_str(indent);
            output.push_str(if indent.contains('\t') { "\t" } else { "    " });
            output.push_str(line.trim_start());
        }
        output.push_str(suffix);
        output
    };
    let tail = text[open.end_byte()..].split('\n').next()?;
    let (pos, new_text) = if tail.trim().is_empty() || tail.trim_start().starts_with("//") {
        let mut cursor = body.walk();
        let indent = body.named_children(&mut cursor).find_map(|child| {
            if child.is_extra() || child.start_position().row == open.end_position().row {
                return None;
            }
            let start = child.start_byte();
            let prefix = &text[start - child.start_position().column..start];
            (prefix.trim().is_empty() && !prefix.is_empty()).then_some(prefix)
        });
        let fallback;
        let indent = match indent {
            Some(indent) => indent,
            None => {
                let line =
                    &text[open.start_byte() - open.start_position().column..open.start_byte()];
                fallback = format!("{}    ", &line[..line.len() - line.trim_start().len()]);
                &fallback
            }
        };
        let pos = Position {
            line: open.end_position().row as u32 + 1,
            character: 0,
        };
        (pos, write_property(indent, indent, nl))
    } else {
        let space = if tail.starts_with([' ', '\t']) {
            ""
        } else {
            " "
        };
        let pos = al_syntax::ts_range_to_syntax(&open.range(), text.as_bytes())
            .end
            .into();
        let line = &text[open.start_byte() - open.start_position().column..open.start_byte()];
        (
            pos,
            write_property(" ", &line[..line.len() - line.trim_start().len()], space),
        )
    };
    Some(TextEdit {
        range: Range {
            start: pos,
            end: pos,
        },
        new_text,
    })
}

pub(super) fn block(header: &str, body: &str) -> String {
    let mut out = format!("{header}\n{{\n");
    for line in body.lines() {
        out.push('\t');
        out.push_str(line);
        out.push('\n');
    }
    out.push_str("}\n");
    out
}

// AL0304 counts the emitted identifier, including quotes and doubled
// quotes. Keep the suffix intact even for a name at the compiler limit.
pub(super) fn fresh_name(names: &mut HashSet<String>, stem: &str, suffix: &str) -> String {
    const MAX: usize = 120;
    let mut base: String = stem.chars().take(MAX).collect();
    for number in 1.. {
        let suffix = if number == 1 {
            suffix.to_string()
        } else {
            format!("{suffix}{number}")
        };
        loop {
            let name = format!("{base}{suffix}");
            let token = quote_identifier_value(&name);
            if token.encode_utf16().count() <= MAX {
                if names.insert(identifier_key(&name)) {
                    return token;
                }
                break;
            }
            base.pop();
        }
    }
    unreachable!()
}
