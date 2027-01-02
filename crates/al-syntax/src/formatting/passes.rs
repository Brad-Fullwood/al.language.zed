//! Post-processing passes over the fully formatted buffer.
//!
//! Each takes the buffer by value so the main pass can chain them without
//! cloning, each is a strict no-op at its option default, and each is
//! idempotent.

use super::options::{indent_unit, BlankLinesBetweenProcedures, BraceStyle, FormatOptions};
use super::text::{
    contains_char_outside_strings, first_top_level, has_line_comment_outside_strings, join_lines,
    leading_ws, strip_comments,
};

/// Byte offset of the property-assignment `=` (the first top-level `=` that is
/// not part of `:=`, `<=`, `>=`, `<>`, `!=`, or `==`). `None` if absent.
fn property_eq_pos(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut paren = 0i32;
    let mut bracket = 0i32;
    for span in crate::lexical::LineScanner::new(s, false) {
        if span.kind != crate::lexical::SpanKind::Code {
            continue;
        }
        for (offset, b) in span.text.bytes().enumerate() {
            let absolute = span.start + offset;
            match b {
                b'(' => paren += 1,
                b')' => paren -= 1,
                b'[' => bracket += 1,
                b']' => bracket -= 1,
                b'=' if paren == 0 && bracket == 0 => {
                    let prev = if absolute > 0 { bytes[absolute - 1] } else { 0 };
                    let next = bytes.get(absolute + 1).copied().unwrap_or(0);
                    if !matches!(prev, b':' | b'<' | b'>' | b'!' | b'=') && next != b'=' {
                        return Some(absolute);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// A property name is a single ASCII identifier (`Caption`, `TableRelation`,
/// `Permissions`, …): non-empty, only alphanumerics and underscores.
fn is_property_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// True if `trimmed` (an already-trimmed line) opens a property statement —
/// `Name = value …`. Rejects comments, attributes, sub-block openers (`fields`
/// + `{`), and executable assignments (`x := …`) via the name/`=` checks.
pub(super) fn is_property_opener(trimmed: &str) -> bool {
    if trimmed.is_empty()
        || trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || trimmed.starts_with('[')
        || trimmed.ends_with('{')
    {
        return false;
    }
    match property_eq_pos(trimmed) {
        Some(pos) => is_property_name(trimmed[..pos].trim()),
        None => false,
    }
}

/// Case-insensitive sort key for a property statement: its name (the text
/// before the top-level `=`), lower-cased.
fn property_sort_key(first_line: &str) -> String {
    let t = first_line.trim();
    match property_eq_pos(t) {
        Some(pos) => t[..pos].trim().to_ascii_lowercase(),
        None => t.to_ascii_lowercase(),
    }
}

/// Sorting moves whole lines. A `;` followed by another property on the same
/// line cannot end the group if that property continues on the next line.
fn ends_property_group(mut code: &str) -> bool {
    while let Some(end) = first_top_level(code, b';') {
        code = code[end + 1..].trim_start();
        if !is_property_opener(code) {
            return true;
        }
    }
    false
}

/// PRE-PASS — `sort_properties`. Within each object body, sort every contiguous
/// run of object-level (brace depth 1) property statements case-insensitively
/// by property name. Multi-line property values move as a single unit. Nothing
/// below depth 1 (fields/keys/layout/actions/triggers/procedures) is touched.
///
/// Runs before the indentation pass, so the indentation is computed for the
/// final line order. See the call site in `format_al`.
pub(super) fn sort_object_properties(text: String, options: &FormatOptions) -> String {
    if !options.sort_properties {
        return text;
    }
    let mut out = Vec::new();
    let mut run: Vec<Vec<String>> = Vec::new();
    let mut group = Vec::new();
    let mut depth: i32 = 0; // brace depth BEFORE the current line
    let mut in_block = false;

    fn flush(run: &mut Vec<Vec<String>>, out: &mut Vec<String>) {
        if run.is_empty() {
            return;
        }
        // Stable sort keeps equal-named properties in source order.
        run.sort_by(|a, b| property_sort_key(&a[0]).cmp(&property_sort_key(&b[0])));
        for prop in run.drain(..) {
            out.extend(prop);
        }
    }

    for line in text.lines() {
        let in_property =
            !group.is_empty() || (depth == 1 && !in_block && is_property_opener(line.trim()));
        let (code, still_open) = strip_comments(line, in_block);
        in_block = still_open;
        depth = (depth + crate::count_net_delimiters(&code, '{', '}')).max(0);

        // A line can close one object and open another without changing depth.
        // Keep braces and the start of a trailing block comment in place.
        let complete = in_property && ends_property_group(&code);
        if !in_property
            || contains_char_outside_strings(&code, &['{', '}'])
            || (complete && in_block)
        {
            flush(&mut run, &mut out);
            out.append(&mut group);
            out.push(line.to_string());
            continue;
        }

        group.push(line.to_string());
        if complete {
            run.push(std::mem::take(&mut group));
        }
    }
    flush(&mut run, &mut out);
    // Leave an unfinished property in place at EOF.
    out.extend(group);
    join_lines(out)
}

/// Member-start lines that the blank-line pass treats as "the next procedure":
/// an attribute block, or a procedure/trigger header.
fn is_procedure_member_start(trimmed: &str) -> bool {
    if trimmed.starts_with('[') {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("procedure ")
        || lower.starts_with("local procedure ")
        || lower.starts_with("internal procedure ")
        || lower.starts_with("protected procedure ")
        || lower.starts_with("trigger ")
}

/// Normalize the blank-line gap
/// between a member-level `end;` and the following procedure/trigger member
/// (or its leading attribute block) to the configured count. Inserts blanks
/// when none exist; leaves everything else alone.
pub(super) fn normalize_blank_lines_between_procedures(
    text: String,
    options: &FormatOptions,
) -> String {
    let desired = match options.blank_lines_between_procedures {
        BlankLinesBetweenProcedures::Preserve => return text,
        BlankLinesBetweenProcedures::One => 1,
        BlankLinesBetweenProcedures::Two => 2,
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        out.push(line.to_string());

        // A member-closing `end;` is `<indent>end;` (procedure/trigger bodies
        // sit one indent inside their object; nested `end;` is deeper, so the
        // sibling-indent check below filters those out anyway).
        if line.trim().eq_ignore_ascii_case("end;") {
            let end_indent = leading_ws(line);
            let mut j = i + 1;
            while j < lines.len() && lines[j].trim().is_empty() {
                j += 1;
            }
            if j < lines.len() {
                let next = lines[j];
                if leading_ws(next) == end_indent && is_procedure_member_start(next.trim()) {
                    for _ in 0..desired {
                        out.push(String::new());
                    }
                    i = j; // skip the original blank gap; emit `next` next loop
                    continue;
                }
            }
        }
        i += 1;
    }
    join_lines(out)
}

/// PASS 3 — `max_line_length`. Wrap over-long single-line property statements
/// by splitting at top-level commas (never inside `()`, `[]`, or a string).
/// Continuation lines are indented one unit past the opener — matching how the
/// main pass indents an already-multi-line property — so re-formatting is a
/// no-op. A property with no top-level comma (one long token) is left intact.
pub(super) fn wrap_long_property_lines(text: String, options: &FormatOptions) -> String {
    let max = options.max_line_length;
    if max == 0 {
        return text;
    }
    let unit = indent_unit(options);
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut in_continuation = false;
    for line in lines {
        let trimmed = line.trim();
        let is_comment =
            trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*');

        let wrappable = !in_continuation
            && trimmed.ends_with(';')
            && is_property_opener(trimmed)
            && line.chars().count() > max;
        if wrappable {
            out.extend(wrap_property_line(line, &unit));
        } else {
            out.push(line.to_string());
        }

        // Mirror the main pass's property-continuation tracking so a wrapped
        // (now multi-line) property is not re-examined as a fresh opener.
        if in_continuation && trimmed.ends_with(';') {
            in_continuation = false;
        } else if !in_continuation && !is_comment && trimmed.ends_with(',') {
            in_continuation = true;
        }
    }
    join_lines(out)
}

/// Split one over-long property line at top-level commas. Returns the original
/// line unchanged (as a single element) when there is nothing to split.
fn wrap_property_line(line: &str, unit: &str) -> Vec<String> {
    let opener_indent = leading_ws(line);
    let content = line.trim();

    // Collect top-level comma positions (paren/bracket/string aware).
    let mut cuts: Vec<usize> = Vec::new();
    let mut paren = 0i32;
    let mut bracket = 0i32;
    for span in crate::lexical::LineScanner::new(content, false) {
        if span.kind != crate::lexical::SpanKind::Code {
            continue;
        }
        for (offset, b) in span.text.bytes().enumerate() {
            match b {
                b'(' => paren += 1,
                b')' => paren -= 1,
                b'[' => bracket += 1,
                b']' => bracket -= 1,
                b',' if paren == 0 && bracket == 0 => cuts.push(span.start + offset),
                _ => {}
            }
        }
    }

    if cuts.is_empty() {
        return vec![line.to_string()];
    }

    let cont_indent = format!("{opener_indent}{unit}");
    let mut out = Vec::with_capacity(cuts.len() + 1);
    let mut seg_start = 0;
    for (idx, &cut) in cuts.iter().enumerate() {
        // Include the comma at the end of this segment.
        let seg = content[seg_start..=cut].trim();
        let indent = if idx == 0 {
            opener_indent
        } else {
            &cont_indent
        };
        out.push(format!("{indent}{seg}"));
        seg_start = cut + 1;
    }
    // Final segment (carries the terminating `;`).
    let seg = content[seg_start..].trim();
    out.push(format!("{cont_indent}{seg}"));
    out
}

/// True if a stand-alone `{` may be merged onto `prev`. Rejects block keywords
/// (`begin`/`end`), closers (`}`), comment lines, lines already ending in `{`,
/// and — critically — any line carrying a trailing `//` comment (merging there
/// would comment the brace out and produce invalid AL).
///
/// It also rejects every line that the indentation pass classifies as a block
/// opener in its own right: a statement terminator (`;`), a single-statement
/// opener (`then`, `do`), `case … of`, a case label (`:`), `repeat`, `var` and
/// `else`. A stand-alone `{` never follows one of those in valid AL, and
/// merging there would change what the indentation pass sees on a re-run, so
/// the pass would not be idempotent.
fn is_mergeable_brace_target(prev: &str) -> bool {
    let t = prev.trim();
    if t.is_empty()
        || t == "}"
        || t.ends_with('{')
        || t.ends_with(';')
        || t.ends_with(':')
        || t.starts_with("//")
        || t.starts_with("/*")
        || t.starts_with('*')
    {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    if lower == "begin"
        || lower.ends_with(" begin")
        || lower == "end"
        || lower == "end;"
        || lower.starts_with("end ")
        || lower.starts_with("end;")
    {
        return false;
    }
    for kw in ["then", "do", "of", "repeat", "var", "else"] {
        if lower == kw || lower.ends_with(&format!(" {kw}")) {
            return false;
        }
    }
    // CRITICAL: never merge onto a line with a trailing line comment.
    !has_line_comment_outside_strings(t)
}

/// PRE-PASS — `brace_style`. `SameLine` merges a stand-alone `{` onto the
/// preceding mergeable opener line. `NextLine` moves a `{` that ends an object,
/// section or member header line onto its own line, as Microsoft's formatter
/// does. Neither value touches `begin`/`end` or a closing `}`.
///
/// Runs before the indentation pass so the indentation is computed for the
/// final line layout. See the call site in `format_al`.
pub(super) fn apply_brace_style(text: &str, options: &FormatOptions) -> String {
    if matches!(options.brace_style, BraceStyle::NextLine) {
        return split_trailing_braces(text);
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    for line in lines {
        if line.trim() == "{" {
            let do_merge = out
                .last()
                .map(|p| is_mergeable_brace_target(p))
                .unwrap_or(false);
            if do_merge {
                let prev = out.last().unwrap().trim_end().to_string();
                *out.last_mut().unwrap() = format!("{prev} {{");
                continue;
            }
        }
        out.push(line.to_string());
    }
    join_lines(out)
}

/// Collect split points for the entire trailing run of opening braces. Moving
/// only the last one exposes another on the next format. Comments stay with
/// the preceding token, and a brace already first on the line needs no split.
fn trailing_brace_splits(line: &str, in_block_comment: bool, splits: &mut Vec<usize>) -> bool {
    let mut scanner = crate::lexical::LineScanner::new(line, in_block_comment);
    splits.clear();
    let mut seen_code = false;
    for span in scanner.by_ref() {
        match span.kind {
            crate::lexical::SpanKind::Code => {
                for (i, c) in span.text.char_indices() {
                    if c.is_whitespace() {
                        continue;
                    }
                    if c == '{' && seen_code {
                        splits.push(span.start + i);
                    } else {
                        splits.clear();
                    }
                    seen_code = true;
                }
            }
            crate::lexical::SpanKind::String => {
                splits.clear();
                seen_code = true;
            }
            _ => {}
        }
    }
    scanner.ends_in_block_comment()
}

/// `NextLine`: `table 1 T {` becomes `table 1 T` and `{` on the next line. A
/// trailing comment travels with the brace, as in Microsoft's formatter.
/// Standard route checked: Microsoft's formatter is a .NET assembly with no
/// Rust binding, so the rule is reproduced from its output on probe files.
fn split_trailing_braces(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut in_block = false;
    let mut changed = false;
    let mut splits = Vec::new();
    for line in text.lines() {
        let started_in_block = in_block;
        in_block = trailing_brace_splits(line, in_block, &mut splits);
        let mut start = 0;
        if !started_in_block && !line.trim_start().starts_with('#') {
            for &pos in &splits {
                out.push(line[start..pos].trim_end().to_string());
                start = pos;
                changed = true;
            }
        }
        out.push(line[start..].to_string());
    }
    if changed {
        join_lines(out)
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_mergeable_brace_target, is_procedure_member_start, is_property_name, is_property_opener,
        property_eq_pos, wrap_long_property_lines, wrap_property_line,
    };
    use crate::formatting::{format_al, BlankLinesBetweenProcedures, BraceStyle, FormatOptions};

    const SORT_INPUT: &str = "\
table 50100 Test
{
    DataPerCompany = true;
    Caption = 'Test';
    DataClassification = ToBeClassified;

    fields
    {
        field(1; \"No.\"; Code[20])
        {
            Zzz = 1;
            Aaa = 2;
        }
    }
}
";

    #[test]
    fn sort_properties_orders_object_level_run() {
        let opts = FormatOptions {
            sort_properties: true,
            ..Default::default()
        };
        let out = format_al(SORT_INPUT, &opts);
        // Object-level run is sorted case-insensitively: Caption, Data..., Data...
        let cap = out.find("Caption").unwrap();
        let dcl = out.find("DataClassification").unwrap();
        let dpc = out.find("DataPerCompany").unwrap();
        assert!(cap < dcl && dcl < dpc, "object props not sorted:\n{out}");
        // Field-level (depth 3) properties must NOT be reordered.
        assert!(
            out.find("Zzz = 1;").unwrap() < out.find("Aaa = 2;").unwrap(),
            "depth-3 field properties must be left untouched:\n{out}"
        );
    }

    #[test]
    fn sort_properties_default_is_noop() {
        let opts = FormatOptions::default();
        let out = format_al(SORT_INPUT, &opts);
        // Default preserves source order.
        assert!(
            out.find("DataPerCompany").unwrap() < out.find("Caption").unwrap(),
            "default must preserve property source order:\n{out}"
        );
    }

    #[test]
    fn sort_properties_is_idempotent() {
        let opts = FormatOptions {
            sort_properties: true,
            ..Default::default()
        };
        let pass1 = format_al(SORT_INPUT, &opts);
        let pass2 = format_al(&pass1, &opts);
        assert_eq!(pass1, pass2, "sort_properties must be idempotent");
    }

    #[test]
    fn sort_properties_is_idempotent_when_the_run_is_indented_unevenly() {
        // Found by `property_formatting::fixtures::mutated_fixture_every_option_is_idempotent`
        // (seed 747ab1ed). A mutated fixture puts `{` after an `if … then`, so the
        // pending single-statement indent drains on the first property and the two
        // properties of the run end up at different indentation. Sorting moved each
        // line together with its leading whitespace, so the next run re-derived the
        // indentation from the new order and the two lines traded indents forever.
        let input = "\
if Cond then
{
    Zulu = 1;
    Alpha = 2;
}
";
        let opts = FormatOptions {
            sort_properties: true,
            ..Default::default()
        };
        let pass1 = format_al(input, &opts);
        let pass2 = format_al(&pass1, &opts);
        assert_eq!(pass1, pass2, "sorting an unevenly indented run must settle");
    }

    #[test]
    fn sort_properties_keeps_multiline_value_intact() {
        // A multi-line property must move as one unit, keeping its
        // continuation line attached.
        let input = "\
codeunit 50100 T
{
    Zulu = 1;
    Permissions = tabledata A = rm,
        tabledata B = r;
    Alpha = 2;
}
";
        let opts = FormatOptions {
            sort_properties: true,
            ..Default::default()
        };
        let out = format_al(input, &opts);
        // Order: Alpha, Permissions, Zulu — and the Permissions continuation
        // stays directly under its opener.
        assert!(out.find("Alpha").unwrap() < out.find("Permissions").unwrap());
        assert!(out.find("Permissions").unwrap() < out.find("Zulu").unwrap());
        assert!(
            out.contains("Permissions = tabledata A = rm,\n        tabledata B = r;"),
            "multi-line value must stay intact:\n{out}"
        );
        let pass2 = format_al(&out, &opts);
        assert_eq!(out, pass2, "must remain idempotent with multi-line values");
    }

    #[test]
    fn sort_properties_moves_an_inline_caption_with_its_continuation() {
        let input = "\
page 50130 Example
{
    SourceTable = Customer;
    ApplicationArea = All; /* joined } */ Caption = 'A; {B}', // label options
        MaxLength = 30;
    Editable = true;
}
";
        let opts = FormatOptions {
            sort_properties: true,
            ..Default::default()
        };
        let out = format_al(input, &opts);
        assert_eq!(
            out,
            "\
page 50130 Example
{
    ApplicationArea = All; /* joined } */ Caption = 'A; {B}', // label options
        MaxLength = 30;
    Editable = true;
    SourceTable = Customer;
}
"
        );
        assert_eq!(out, format_al(&out, &opts));
    }

    // blank_lines_between_procedures

    const PROC_NO_GAP: &str = "\
codeunit 50100 T
{
    procedure A()
    begin
    end;
    procedure B()
    begin
    end;
}
";

    #[test]
    fn blank_lines_two_inserts_two() {
        let opts = FormatOptions {
            blank_lines_between_procedures: BlankLinesBetweenProcedures::Two,
            ..Default::default()
        };
        let out = format_al(PROC_NO_GAP, &opts);
        assert!(
            out.contains("    end;\n\n\n    procedure B()"),
            "expected two blank lines between procedures:\n{out}"
        );
    }

    #[test]
    fn blank_lines_one_normalizes_existing_gap() {
        // Three existing blanks (collapsed to one by the main pass) become one.
        let input = "\
codeunit 50100 T
{
    procedure A()
    begin
    end;



    procedure B()
    begin
    end;
}
";
        let opts = FormatOptions {
            blank_lines_between_procedures: BlankLinesBetweenProcedures::One,
            ..Default::default()
        };
        let out = format_al(input, &opts);
        assert!(
            out.contains("    end;\n\n    procedure B()"),
            "expected exactly one blank line:\n{out}"
        );
        assert!(
            !out.contains("    end;\n\n\n    procedure B()"),
            "must not leave two blanks:\n{out}"
        );
    }

    #[test]
    fn blank_lines_counts_from_attribute_block() {
        // The gap is measured to the leading attribute, not the procedure.
        let input = "\
codeunit 50100 T
{
    procedure A()
    begin
    end;
    [IntegrationEvent(false, false)]
    procedure B()
    begin
    end;
}
";
        let opts = FormatOptions {
            blank_lines_between_procedures: BlankLinesBetweenProcedures::Two,
            ..Default::default()
        };
        let out = format_al(input, &opts);
        assert!(
            out.contains("    end;\n\n\n    [IntegrationEvent(false, false)]"),
            "blanks must be inserted before the attribute block:\n{out}"
        );
    }

    #[test]
    fn blank_lines_default_is_noop() {
        let opts = FormatOptions::default();
        let out = format_al(PROC_NO_GAP, &opts);
        // Preserve: no blank inserted between A's end; and procedure B.
        assert!(
            out.contains("    end;\n    procedure B()"),
            "default must preserve the (absent) gap:\n{out}"
        );
    }

    #[test]
    fn blank_lines_is_idempotent() {
        let opts = FormatOptions {
            blank_lines_between_procedures: BlankLinesBetweenProcedures::Two,
            ..Default::default()
        };
        let pass1 = format_al(PROC_NO_GAP, &opts);
        let pass2 = format_al(&pass1, &opts);
        assert_eq!(pass1, pass2, "blank_lines must be idempotent");
    }

    // max_line_length

    const LONG_PROP: &str = "\
codeunit 50100 T
{
    Permissions = tabledata Aaaaaaaaaaaaaaaaaaaaaaaaa = rm, tabledata Bbbbbbbbbbbbbbbbbbbbbb = r;
}
";

    #[test]
    fn max_line_length_wraps_at_top_level_comma() {
        let opts = FormatOptions {
            max_line_length: 60,
            ..Default::default()
        };
        let out = format_al(LONG_PROP, &opts);
        assert!(
            out.contains("= rm,\n        tabledata Bbbbbbbbbbbbbbbbbbbbbb = r;"),
            "long property must wrap at the top-level comma:\n{out}"
        );
    }

    #[test]
    fn max_line_length_does_not_split_inside_string() {
        // The only comma is inside a string literal — leave the line intact
        // even though it exceeds the limit.
        let input = "\
codeunit 50100 T
{
    Caption = 'Hello, World this is a very long caption indeed yes';
}
";
        let opts = FormatOptions {
            max_line_length: 20,
            ..Default::default()
        };
        let out = format_al(input, &opts);
        assert!(
            out.contains("    Caption = 'Hello, World this is a very long caption indeed yes';"),
            "must not split inside a string literal:\n{out}"
        );
    }

    #[test]
    fn max_line_length_default_is_noop() {
        let opts = FormatOptions::default(); // max_line_length = 0
        let out = format_al(LONG_PROP, &opts);
        assert!(
            out.contains(
                "    Permissions = tabledata Aaaaaaaaaaaaaaaaaaaaaaaaa = rm, tabledata Bbbbbbbbbbbbbbbbbbbbbb = r;"
            ),
            "max_line_length=0 must leave long lines intact:\n{out}"
        );
    }

    #[test]
    fn max_line_length_is_idempotent() {
        let opts = FormatOptions {
            max_line_length: 60,
            ..Default::default()
        };
        let pass1 = format_al(LONG_PROP, &opts);
        let pass2 = format_al(&pass1, &opts);
        assert_eq!(pass1, pass2, "max_line_length must be idempotent");
    }

    // brace_style

    const BRACE_INPUT: &str = "\
table 50100 Test
{
    fields
    {
        field(1; \"No.\"; Code[20])
        {
        }
    }
}
";

    #[test]
    fn brace_style_same_line_merges_openers() {
        let opts = FormatOptions {
            brace_style: BraceStyle::SameLine,
            ..Default::default()
        };
        let out = format_al(BRACE_INPUT, &opts);
        assert!(out.contains("table 50100 Test {"), "object brace:\n{out}");
        assert!(out.contains("    fields {"), "sub-block brace:\n{out}");
        assert!(
            out.contains("        field(1; \"No.\"; Code[20]) {"),
            "field brace:\n{out}"
        );
    }

    #[test]
    fn brace_style_default_keeps_own_line_braces() {
        let opts = FormatOptions::default(); // NextLine
        let out = format_al(BRACE_INPUT, &opts);
        assert!(
            out.contains("table 50100 Test\n{"),
            "NextLine leaves own-line braces where they are:\n{out}"
        );
    }

    // Input and expected output for the NextLine tests. The expected text is
    // the output of Microsoft's formatter (al-msfmt) on the input.
    const NEXT_LINE_INPUT: &str = "\
table 50100 Test {
    fields {
        field(1; Code; Code[20]) {
            Caption = 'x{y'; // a { here
        }
        field(2; \"A{B\"; Integer) { // note
        }
    }
    keys {
        key(PK; Code) {
            Clustered = true;
        }
    }
    procedure A()
    begin
        /* open { */
        Message('{');
    end;
}
";
    const NEXT_LINE_MSFMT: &str = "\
table 50100 Test
{
    fields
    {
        field(1; Code; Code[20])
        {
            Caption = 'x{y'; // a { here
        }
        field(2; \"A{B\"; Integer)
        { // note
        }
    }
    keys
    {
        key(PK; Code)
        {
            Clustered = true;
        }
    }
    procedure A()
    begin
        /* open { */
        Message('{');
    end;
}
";

    #[test]
    fn brace_style_next_line_matches_microsoft() {
        let opts = FormatOptions {
            brace_style: BraceStyle::NextLine,
            ..Default::default()
        };
        assert_eq!(format_al(NEXT_LINE_INPUT, &opts), NEXT_LINE_MSFMT);
    }

    #[test]
    fn brace_style_splits_all_trailing_openers_in_one_pass() {
        let opts = FormatOptions::default();
        for (input, expected) in [
            (
                "codeunit 50100 \"Alc Contract\" { {\n}\n",
                "codeunit 50100 \"Alc Contract\"\n{\n    {\n    }\n",
            ),
            ("{{{\n", "{\n    {\n        {\n"),
            (
                "table 50100 T { /* { */ { // tail\n}\n",
                "table 50100 T\n{ /* { */\n    { // tail\n    }\n",
            ),
            (
                "table 50100 \"T {{\" {\nfields {\n}\nCaption = '{{';\n}\n",
                "table 50100 \"T {{\"\n{\n    fields\n    {\n    }\n    Caption = '{{';\n}\n",
            ),
        ] {
            let once = format_al(input, &opts);
            assert_eq!(once, expected, "input: {input}");
            assert_eq!(format_al(&once, &opts), once, "input: {input}");
        }
    }

    #[test]
    fn brace_style_next_line_is_idempotent_and_same_line_round_trips() {
        let next = FormatOptions::default();
        assert_eq!(format_al(NEXT_LINE_MSFMT, &next), NEXT_LINE_MSFMT);
        let same = FormatOptions {
            brace_style: BraceStyle::SameLine,
            ..Default::default()
        };
        let merged = format_al(NEXT_LINE_MSFMT, &same);
        assert!(merged.contains("table 50100 Test {"), "got:\n{merged}");
        assert_eq!(format_al(&merged, &same), merged);
    }

    #[test]
    fn brace_style_is_idempotent() {
        let opts = FormatOptions {
            brace_style: BraceStyle::SameLine,
            ..Default::default()
        };
        let pass1 = format_al(BRACE_INPUT, &opts);
        let pass2 = format_al(&pass1, &opts);
        assert_eq!(pass1, pass2, "brace_style must be idempotent");
    }

    #[test]
    fn brace_style_does_not_merge_onto_a_single_statement_opener() {
        // Found by `property_formatting::fixtures::mutated_fixture_every_option_is_idempotent`.
        // `if … then` opens a single-statement indent. Merging the `{` onto it removed
        // that opener on the next run, so the body dedented by one level every pass.
        let input = "\
        if Rec.Status = Rec.Status::Posted then
                {
                    ApplicationArea = All;
";
        let opts = FormatOptions {
            brace_style: BraceStyle::SameLine,
            ..Default::default()
        };
        let pass1 = format_al(input, &opts);
        assert!(
            !pass1.contains("then {"),
            "a `{{` must not merge onto `if … then`:\n{pass1}"
        );
        assert_eq!(pass1, format_al(&pass1, &opts));
    }

    #[test]
    fn brace_style_does_not_merge_onto_a_statement_terminator() {
        let input = "\
    Caption = 'x';
    {
    }
";
        let opts = FormatOptions {
            brace_style: BraceStyle::SameLine,
            ..Default::default()
        };
        let pass1 = format_al(input, &opts);
        assert!(!pass1.contains("; {"), "merged past a `;`:\n{pass1}");
        assert_eq!(pass1, format_al(&pass1, &opts));
    }

    #[test]
    fn brace_style_leaves_begin_end_untouched() {
        let input = "\
codeunit 50100 T
{
    procedure A()
    begin
    end;
}
";
        let opts = FormatOptions {
            brace_style: BraceStyle::SameLine,
            ..Default::default()
        };
        let out = format_al(input, &opts);
        // `begin` keeps its own line; only the object `{` merged onto header.
        assert!(out.contains("codeunit 50100 T {"), "header merge:\n{out}");
        assert!(out.contains("    begin\n"), "begin untouched:\n{out}");
        assert!(out.contains("    end;\n"), "end; untouched:\n{out}");
    }

    #[test]
    fn brace_style_same_line_does_not_comment_out_brace() {
        // CRITICAL: a `{` after a line that ends in a `//` comment must stay on
        // its own line, otherwise the brace gets commented out -> invalid AL.
        let input = "\
table 50100 Test
{
    fields
    {
        field(1; \"No.\"; Code[20]) // pk
        {
        }
    }
}
";
        let opts = FormatOptions {
            brace_style: BraceStyle::SameLine,
            ..Default::default()
        };
        let out = format_al(input, &opts);
        // The brace must NOT be appended after the comment.
        assert!(
            !out.contains("// pk {"),
            "must not comment out the brace:\n{out}"
        );
        // The comment line is intact and the brace remains on its own line.
        assert!(
            out.contains("field(1; \"No.\"; Code[20]) // pk\n"),
            "comment line must be preserved:\n{out}"
        );
        assert!(
            out.contains("// pk\n        {"),
            "brace must remain on its own line:\n{out}"
        );
        // Other (comment-free) braces still merge.
        assert!(out.contains("table 50100 Test {"));
        assert!(out.contains("    fields {"));
        // And the whole thing is still idempotent.
        let pass2 = format_al(&out, &opts);
        assert_eq!(out, pass2, "comment-before-brace case must be idempotent");
    }

    // property_eq_pos / is_property_name / is_property_opener direct tests

    /// A top-level `=` must be found after skipping past `(...)` and `[...]`
    /// spans, on both the open and the close of each: every one of the two
    /// nested spans in this line has to be tracked correctly for the byte
    /// offset returned to be the one after both close.
    #[test]
    fn property_eq_pos_skips_nested_parens_and_brackets() {
        assert_eq!(property_eq_pos("Foo(x=y)[x=y]=z"), Some(13));
    }

    /// The byte before position 0 does not exist: `property_eq_pos` must
    /// short-circuit on `absolute > 0` before indexing `bytes[absolute - 1]`,
    /// for both the `prev` and the `next` lookahead.
    #[test]
    fn property_eq_pos_handles_a_leading_equals_sign() {
        assert_eq!(property_eq_pos("=x"), Some(0));
    }

    /// `:=` is an assignment: the `:` before the `=` disqualifies the match,
    /// so scanning must continue (and here finds nothing else, so the whole
    /// line has no property `=`).
    #[test]
    fn property_eq_pos_rejects_a_walrus_assignment() {
        assert_eq!(property_eq_pos(":=x"), None);
    }

    /// `==` is a comparison: the first `=` is disqualified by the second `=`
    /// right after it, and the second `=` is disqualified by the first `=`
    /// right before it. Neither is a property `=`.
    #[test]
    fn property_eq_pos_rejects_a_double_equals() {
        assert_eq!(property_eq_pos("=="), None);
    }

    #[test]
    fn is_property_name_rejects_empty_and_non_identifier_bytes() {
        assert!(!is_property_name(""));
        assert!(is_property_name("_"));
        assert!(!is_property_name("a b"));
    }

    /// Each rejection in `is_property_opener`'s guard is `||`-chained: an
    /// input where exactly one of them is true, and the rest false, is the
    /// only way to tell a given `||` apart from an `&&` at that position.
    #[test]
    fn is_property_opener_rejects_each_guarded_shape_on_its_own() {
        assert!(!is_property_opener("// a property-shaped comment = 1"));
        assert!(!is_property_opener("*a continuation line = 1"));
        assert!(!is_property_opener("Foo = 1 {"));
    }

    // is_procedure_member_start direct tests

    #[test]
    fn is_procedure_member_start_recognizes_every_member_kind() {
        assert!(is_procedure_member_start("internal procedure Foo()"));
        assert!(is_procedure_member_start("protected procedure Foo()"));
        assert!(is_procedure_member_start("trigger OnRun()"));
        assert!(!is_procedure_member_start("X := 1;"));
    }

    // sort_object_properties: depth accounting for a stray brace

    /// A property value that carries an unbalanced `{` (defensive handling
    /// for malformed or mid-edit source, per the comment at the accumulation
    /// loop) adds to the running brace depth. With the sign wrong, the
    /// object-level depth desyncs from the real brace nesting, and a later
    /// `fields { ... }` block's own contents read as depth 1 again, which
    /// sweeps its field-level properties into the object-level sort.
    #[test]
    fn sort_properties_stray_brace_depth_keeps_nested_properties_out_of_the_run() {
        let input = "\
codeunit 50100 T
{
    Weird = 1,
    {{ 2;
    fields
    {
        Beta = 5;
        Alpha = 2;
    }
}
";
        let opts = FormatOptions {
            sort_properties: true,
            ..Default::default()
        };
        let out = format_al(input, &opts);
        assert!(
            out.find("Beta = 5;").unwrap() < out.find("Alpha = 2;").unwrap(),
            "field-level properties inside fields{{}} must keep source order:\n{out}"
        );
    }

    // wrap_long_property_lines: continuation tracking and the boundary check

    /// The middle line of a continuation opened by a trailing comma (no `,`
    /// or `;` of its own) must not be mistaken for the end of the
    /// continuation, and its last line (ending `;`, with no `,` of its own)
    /// must not be mistaken for a fresh property that wraps on its own.
    #[test]
    fn wrap_long_property_lines_keeps_tracking_through_a_bare_continuation_line() {
        let input = "Foo = 1,\nmiddle_value\nBar = 1, 2;\n".to_string();
        let opts = FormatOptions {
            max_line_length: 5,
            ..Default::default()
        };
        let out = wrap_long_property_lines(input, &opts);
        assert_eq!(
            out, "Foo = 1,\nmiddle_value\nBar = 1, 2;\n",
            "still inside the continuation, so Bar must not be wrapped on its own:\n{out}"
        );
    }

    /// A `//`-comment line that happens to end in `,` must not itself start
    /// a continuation: `is_comment` has to gate the comma check.
    #[test]
    fn wrap_long_property_lines_a_trailing_comment_comma_does_not_start_a_continuation() {
        let input = "// leading comment,\nBar = 1, 2;\n".to_string();
        let opts = FormatOptions {
            max_line_length: 5,
            ..Default::default()
        };
        let out = wrap_long_property_lines(input, &opts);
        assert_eq!(
            out, "// leading comment,\nBar = 1,\n    2;\n",
            "Bar is not in a continuation, so it must still wrap on its own:\n{out}"
        );
    }

    /// Same as above with the spelling of `is_comment` for a line that
    /// continues a block comment (a bare `*`), to reach the third disjunct
    /// in its chain.
    #[test]
    fn wrap_long_property_lines_a_block_comment_continuation_comma_does_not_start_one() {
        let input = "* mid-comment,\nBar = 1, 2;\n".to_string();
        let opts = FormatOptions {
            max_line_length: 5,
            ..Default::default()
        };
        let out = wrap_long_property_lines(input, &opts);
        assert_eq!(
            out, "* mid-comment,\nBar = 1,\n    2;\n",
            "Bar is not in a continuation, so it must still wrap on its own:\n{out}"
        );
    }

    /// A line exactly at `max_line_length` is not wrapped: only a line
    /// strictly longer than the limit is.
    #[test]
    fn wrap_long_property_lines_does_not_wrap_a_line_exactly_at_the_limit() {
        let input = "A = 1, 2;\n".to_string(); // exactly 9 characters
        let opts = FormatOptions {
            max_line_length: 9,
            ..Default::default()
        };
        let out = wrap_long_property_lines(input, &opts);
        assert_eq!(out, "A = 1, 2;\n");
    }

    // wrap_property_line direct test

    /// Same paren/bracket depth tracking as `property_eq_pos`, applied to
    /// top-level commas instead of `=`.
    #[test]
    fn wrap_property_line_skips_commas_nested_in_parens_and_brackets() {
        let unit = "    ";
        assert_eq!(
            wrap_property_line("a(x,y)[x,y],z", unit),
            vec!["a(x,y)[x,y],".to_string(), "    z".to_string()]
        );
    }

    // is_mergeable_brace_target: one input per `||` that no other test reaches

    #[test]
    fn is_mergeable_brace_target_rejects_each_guarded_shape_on_its_own() {
        // First guard: every disjunct not already covered by an existing
        // brace_style test.
        assert!(!is_mergeable_brace_target("foo{"));
        assert!(!is_mergeable_brace_target("// comment"));
        assert!(!is_mergeable_brace_target("/* comment"));
        assert!(!is_mergeable_brace_target("* continued"));
        // Second guard (begin/end shapes).
        assert!(!is_mergeable_brace_target("if x then begin"));
        assert!(!is_mergeable_brace_target("End"));
        assert!(!is_mergeable_brace_target("end foo"));
    }
}
