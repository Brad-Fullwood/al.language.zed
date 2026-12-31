//! The main pass: a line-by-line indentation state machine.
//!
//! See the module docs of [`crate::formatting`] for the rules it applies.

use super::casing::apply_keyword_casing;
use super::options::{BlankLinesBetweenProcedures, FormatOptions};
use super::passes::{
    apply_brace_style, is_property_opener, normalize_blank_lines_between_procedures,
    sort_object_properties, wrap_long_property_lines,
};
use super::text::{contains_char_outside_strings, strip_comments};

/// See module-level docs for the complete set of rules.
pub fn format_al(text: &str, options: &FormatOptions) -> String {
    format_al_inner(text, options, false)
}

/// `format_al` without the passes that move or split lines: brace style, the
/// property sort and long property wrapping. Range formatting maps old lines
/// to new lines one to one, so the non-blank lines must keep their order and
/// count. The gap between procedures and blank run collapse still apply, and
/// `format_range` aligns the blank runs.
pub(super) fn format_al_keeping_line_count(text: &str, options: &FormatOptions) -> String {
    format_al_inner(text, options, true)
}

fn format_al_inner(text: &str, options: &FormatOptions, keep_line_count: bool) -> String {
    // `str::lines` intentionally strips both LF and CRLF terminators. Keep
    // track of the source convention so a no-op format check stays a no-op on
    // Windows checkouts instead of rewriting every line ending to LF.
    let uses_crlf = text.contains("\r\n");
    // The brace merge and the property sort both run *before* the indentation
    // pass, because both change which line sits at which position.
    //
    // Merging a stand-alone `{` onto the line above changes what the
    // indentation state machine sees on that line, so a merge applied
    // afterwards would leave the file indented for the pre-merge layout.
    //
    // The sort moves whole property statements. Run afterwards it would carry
    // each line's leading whitespace to its new position, and on malformed
    // input a run's members do not all share one indentation level (a `{` after
    // `if … then` drains the pending single-statement indent partway through the
    // run). The next format run then derives the indentation from the new order,
    // and the lines keep trading indents. Sorting first lets the indentation
    // pass compute the indentation for the final line order.
    let braced = if keep_line_count {
        text.to_string()
    } else {
        apply_brace_style(text, options)
    };
    let reordered = if keep_line_count {
        braced
    } else {
        sort_object_properties(braced, options)
    };
    let text: &str = &reordered;

    let mut result = String::with_capacity(text.len());
    let mut indent_level: i32 = 0;
    let mut prev_was_empty = false;

    // Runs of blank lines are collapsed only when a blank-line policy is
    // active. `BlankLinesBetweenProcedures::Preserve` (the default) is
    // documented as a strict no-op, so it must not rewrite files that
    // intentionally use double blank lines.
    let collapse_blank_runs = !matches!(
        options.blank_lines_between_procedures,
        BlankLinesBetweenProcedures::Preserve
    );

    // Track how many single-statement indents are pending (if...then, for...do, while...do)
    let mut slots: Vec<Slot> = Vec::new();
    // The last statement line had no `;`: an `else` may still follow. The
    // pending slots are released at the next code line that is not an `else`.
    let mut deferred_stmt = false;

    // Whether we are inside a `var` section (between `var` and `begin`)
    let mut in_var_section = false;

    // Track unclosed parentheses for multi-line call continuation
    let mut paren_depth: i32 = 0;

    // multi-line property assignments (`Permissions = tabledata A = rm,`)
    // continue on following lines until the terminating `;`. Continuation
    // lines are indented one level past the opener instead of being
    // collapsed to the property's own level.
    let mut in_property_continuation = false;
    // Microsoft's formatter leaves the columns of permission entries
    // untouched, including lists whose first entry follows a bare '='.
    let mut in_permissions = false;

    // A property statement whose `;` is on a later line, and whether its last
    // code line was a bare `else`. The `if` and `else` of a conditional
    // `TableRelation` are parts of its value, not statements.
    let mut in_property_value = false;
    let mut after_property_else = false;

    // Open `case` statements, innermost last. A branch's statement can be
    // another `case`, so each one keeps its own branch state.
    let mut case_stack: Vec<CaseFrame> = Vec::new();

    // Block comments do not consume pending single-statement indentation.
    let mut in_block_comment = false;

    // Open `begin`/`case`/`repeat` blocks, each with the single-statement
    // indentation it suspended. `if R.FindSet() then repeat ... until` and
    // `if A then if B then begin ... end;` are one statement under the
    // outer opener: the slot is consumed by the closing `until`/`end;`, not
    // by the first statement inside the block, which used to shift the rest
    // of the block out one level.
    let mut block_stack: Vec<(BlockKind, i32)> = Vec::new();
    // A suspended slot whose block closed with `end` and no `;`: the
    // statement goes on with `else`.
    let mut pending_else: i32 = 0;

    // Continuation lines (inside open parens, starting with `.`, after a
    // trailing operator or inside a wrapped `if ... then` header) keep their
    // offset from the statement's first line, as in Microsoft's formatter:
    // the line moves by as much as the statement's first line moved. This
    // is the `(old, new)` column of that first line.
    let mut anchor: (usize, usize) = (0, 0);
    // The previous code line leaves its statement open.
    let mut prev_continues = false;
    // A header line (`if`, `while`, `for`, `with`, `foreach`) without its
    // `then`/`do` yet.
    let mut wrapped_opener_open = false;

    let all_lines: Vec<&str> = text.lines().collect();
    for (line_index, line) in all_lines.iter().copied().enumerate() {
        let trimmed = line.trim();
        let started_in_block_comment = in_block_comment;

        // Preserve comment-interior layout byte-for-byte. A closing line with
        // code after `*/` is different: preserve its physical layout, but feed
        // that code tail through the normal state machine so `*/ end;`, calls,
        // and block openers affect every following line correctly.
        let carried_comment_code = if started_in_block_comment {
            let (code, still_open) = strip_comments(trimmed, true);
            in_block_comment = still_open;
            if code.is_empty() {
                result.push_str(line.trim_end());
                result.push('\n');
                prev_was_empty = false;
                continue;
            }
            Some(code)
        } else {
            None
        };

        if trimmed.is_empty() {
            if collapse_blank_runs && prev_was_empty {
                continue;
            }
            prev_was_empty = true;

            // Blank lines drain single-statement stack (MS behavior)
            if !slots.is_empty() {
                indent_level = (indent_level - slots.len() as i32).max(0);
                slots.clear();
            }
            deferred_stmt = false;
            result.push('\n');
            continue;
        }
        prev_was_empty = false;

        // Preprocessor lines other than `#region`/`#endregion` sit at column 0
        // in Microsoft's formatter and take no part in the statement layout:
        // an `if C then` followed by `#pragma ...` still has its body below.
        if !started_in_block_comment && is_column_zero_directive(trimmed) {
            result.push_str(trimmed);
            result.push('\n');
            continue;
        }

        // Block-transition heuristics must look at the code only: a line like
        // `x: Integer; // then begin` must not be treated as ending in
        // `begin`, and neither must `/* … begin … */`. `code`/`code_lower`
        // have every comment span removed, so commented-out braces and
        // keywords can't drive the indent state machine; an unterminated `/*`
        // sets `in_block_comment` for the following lines.
        let code = if let Some(code) = carried_comment_code {
            code
        } else {
            let (code, opens_block_comment) = strip_comments(trimmed, false);
            in_block_comment = opens_block_comment;
            code
        };
        let code_lower = code.to_lowercase();
        // Microsoft's formatter puts each branch of a conditional property
        // value at the level of the property. Its other lines keep their offset.
        let property_value = in_property_value && paren_depth == 0 && !in_property_continuation;
        let is_property_branch = |lower: &str| {
            property_value && (after_property_else || matches!(first_word(lower), "if" | "else"))
        };
        let property_branch = is_property_branch(&code_lower);
        let starts_else =
            !in_property_value && (code_lower == "else" || code_lower.starts_with("else "));
        let continuation = !started_in_block_comment
            && !code.is_empty()
            && !property_branch
            && (paren_depth > 0
                || code.starts_with('.')
                || prev_continues
                || wrapped_opener_open
                || property_value);
        // A header's `then`/`do` on a later line closes the wrapped header
        // and acts as the opener of the statement that follows.
        let wrapped_close = continuation
            && wrapped_opener_open
            && ends_with_then_or_do(&code_lower)
            && paren_depth == 0;
        // A block closed with `end` and no `;` that is not followed by
        // `else` ended its statement after all.
        if deferred_stmt && !code.is_empty() && !continuation {
            if !starts_else {
                indent_level = (indent_level - slots.len() as i32).max(0);
                slots.clear();
            }
            deferred_stmt = false;
        }
        if pending_else > 0 && !starts_else {
            indent_level = (indent_level - pending_else).max(0);
            pending_else = 0;
        }

        // `begin` closes a var section — dedent back to the procedure level
        if in_var_section && (code_lower == "begin" || code_lower.ends_with(" begin")) {
            indent_level = (indent_level - 1).max(0);
            in_var_section = false;
        }

        // An object-level `var` section has no closing `begin`; it
        // ends at the next member declaration: an attribute line
        // (`[EventSubscriber(...)]`) or a procedure/trigger header.
        let opens_var = is_var_header(&code_lower);
        // Microsoft's formatter inserts a blank before a trailing globals
        // block. Preserve existing gaps and comments. The configurable
        // procedure-to-procedure gap does not apply to this declaration.
        if opens_var
            && result
                .lines()
                .next_back()
                .is_some_and(|line| line.trim().eq_ignore_ascii_case("end;"))
        {
            result.push('\n');
        }
        if in_var_section && starts_member(&code_lower) {
            indent_level = (indent_level - 1).max(0);
            in_var_section = false;
        }

        // A `begin` on the line after a case's bare `else` takes the `else`'s
        // level, as it does after an `if`'s `else`. The body's level comes
        // back after the block's `end`, for the `else`'s later statements.
        if !code.is_empty() {
            if let Some(frame) = case_stack.last_mut().filter(|frame| frame.after_bare_else) {
                frame.after_bare_else = false;
                if code_lower == "begin" && frame.in_body {
                    indent_level = (indent_level - 1).max(0);
                    frame.else_block_open = true;
                }
            }
        }

        // `begin` after single-statement openers (if...then begin written separately)
        // drains the single-stmt stack since begin starts a block. An opener
        // that ends in `begin` itself (`if B then begin`) is the statement an
        // outer pending opener is waiting for; its slot is suspended below.
        if !slots.is_empty()
            && (code_lower == "begin" || code_lower.ends_with(" begin"))
            && !opener_with_begin(&code_lower)
            && !wrapped_close
        {
            indent_level = (indent_level - slots.len() as i32).max(0);
            slots.clear();
        }

        // Case label: close previous label body before this new label.
        // Be precise: a case label is "<token>:" with no whitespace before the
        // colon — not `Trigger:` inside a field declaration on the same line,
        // and not `OnValidate:` on a trigger header. Reject lines containing
        // anything other than the label token, optional inner spaces (for
        // multi-word string labels like `"Foo Bar"`) and the trailing colon.
        // Use the code portion (comment stripped) and reject disqualifying
        // characters only when they occur OUTSIDE a string, so a quoted label
        // like `'a;b':` is still a label because its semicolon is quoted.
        let case_frames_at_start = case_stack.len();
        let label_code = code.as_str();
        let is_case_label = !case_stack.is_empty() && is_case_label_code(label_code);
        if is_case_label {
            if let Some(frame) = case_stack.last_mut().filter(|frame| frame.in_body) {
                // Drain any single-stmt from within the previous label body
                if !slots.is_empty() {
                    indent_level = (indent_level - slots.len() as i32).max(0);
                    slots.clear();
                }
                indent_level = (indent_level - 1).max(0);
                frame.in_body = false;
            }
        }

        // The case's own `else` sits at the level of the labels: it closes
        // the open branch body like a label does. An `else` is the case's
        // when the innermost case has no `begin` block open and no `if` in
        // the branch still waits for its `else`.
        let is_case_else = starts_else
            && case_stack
                .last()
                .is_some_and(|frame| frame.begin_depth == 0 && frame.open_ifs == 0);
        if is_case_else {
            // A slot still pending here belongs to an opener that takes no
            // `else` (`for`, `while`) or to text mid-edit. The case's `else`
            // ends that statement.
            let pending = slots.len() as i32 + pending_else;
            indent_level = (indent_level - pending).max(0);
            slots.clear();
            pending_else = 0;
            if let Some(frame) = case_stack.last_mut().filter(|frame| frame.in_body) {
                indent_level = (indent_level - 1).max(0);
                frame.in_body = false;
            }
        }

        let is_close = code_lower == "}"
            || code_lower == "end;"
            || code_lower == "end"
            || code_lower.starts_with("end;")
            || code_lower.starts_with("end ");

        // The block after a case's bare `else` closed on this line.
        let mut resume_else_body = false;
        if is_close {
            if !slots.is_empty() {
                indent_level = (indent_level - slots.len() as i32).max(0);
                slots.clear();
            }
            // Close var section if still open (e.g., object-level `var` closed by `}`)
            if in_var_section {
                indent_level = (indent_level - 1).max(0);
                in_var_section = false;
            }
            // Inside a case: determine if this end; closes a begin block
            // within the case, or the label body / case itself
            if let Some(frame) = case_stack.last_mut() {
                if frame.begin_depth > 0 {
                    // This end; closes a begin block within the case
                    frame.begin_depth -= 1;
                    if frame.begin_depth == 0 && frame.else_block_open {
                        frame.else_block_open = false;
                        resume_else_body = true;
                    }
                } else if frame.in_body {
                    // No nested begin: this end; closes the case block itself
                    indent_level = (indent_level - 1).max(0);
                    case_stack.pop();
                } else if code_lower != "}" {
                    // Case block close with no body open: after `1: X;`
                    // labels, `else X;` or `else begin ... end;`. An `end`
                    // with no `;` closes a case that an `else` follows.
                    case_stack.pop();
                }
            }
            indent_level = (indent_level - 1).max(0);
        }

        // `else` after single-statement if-then: drain remaining single-stmt depth
        if !is_close && starts_else && !slots.is_empty() {
            // The `else` pairs with the innermost `if` that has no `else` yet.
            // Slots above it are finished statements. An `if` further out
            // keeps its slot, so a nested `if A then if B then X else Y else Z`
            // lines the second `else` up with `if A`.
            let keep = slots
                .iter()
                .rposition(|slot| slot.is_if && !slot.in_else)
                .unwrap_or(0);
            indent_level = (indent_level - (slots.len() - keep) as i32).max(0);
            slots.truncate(keep);
        }

        let is_until = code_lower.starts_with("until ") || code_lower == "until";
        if is_until {
            if !slots.is_empty() {
                indent_level = (indent_level - slots.len() as i32).max(0);
                slots.clear();
            }
            indent_level = (indent_level - 1).max(0);
        }

        let next_is_chain = code.is_empty()
            && !started_in_block_comment
            && next_code_line(&all_lines, line_index)
                .is_some_and(|next| next.trim_start().starts_with('.'));
        // Microsoft's formatter indents a comment like the code line below it
        // when that line is a case label or an `else`, which sit left of the
        // statement the comment follows.
        let comment_level: Option<i32> = if code.is_empty() && !started_in_block_comment {
            next_code_line(&all_lines, line_index).and_then(|next| {
                let (next_code, _) = strip_comments(next.trim(), false);
                let next_lower = next_code.to_lowercase();
                // The branch ignores continuation offsets from a trailing `=`
                // or an incomplete header. Its comment must do the same.
                if is_property_branch(&next_lower) {
                    return Some(indent_level);
                }
                let in_branch_body = case_stack.last().is_some_and(|frame| frame.in_body);
                let next_is_else = next_lower == "else" || next_lower.starts_with("else ");
                let case_else = next_is_else
                    && case_stack
                        .last()
                        .is_some_and(|frame| frame.begin_depth == 0 && frame.open_ifs == 0);
                let case_end = (next_lower == "end" || next_lower == "end;")
                    && case_stack
                        .last()
                        .is_some_and(|frame| frame.in_body && frame.begin_depth == 0);
                // Documentation before a procedure, attribute or a second
                // var section belongs to that member. Documentation before
                // another variable stays at the variable's indentation.
                if in_var_section
                    && (starts_member(&next_lower)
                        || next_lower == "begin"
                        || next_lower.starts_with('}'))
                {
                    Some(indent_level - 1)
                } else if case_end {
                    Some(indent_level - slots.len() as i32 - 2)
                } else if in_branch_body
                    && (case_else || (!case_stack.is_empty() && is_case_label_code(&next_code)))
                {
                    Some(indent_level - slots.len() as i32 - 1)
                } else if next_is_else && !slots.is_empty() && pending_else == 0 {
                    let keep = slots
                        .iter()
                        .rposition(|slot| slot.is_if && !slot.in_else)
                        .unwrap_or(0);
                    Some(indent_level - (slots.len() - keep) as i32)
                } else {
                    None
                }
            })
        } else {
            None
        };
        let old_cols = leading_columns(line, options.tab_size);
        let level_cols = indent_level.max(0) as usize * options.tab_size;
        let print_cols = if let Some(level) = comment_level {
            level.max(0) as usize * options.tab_size
        } else if in_permissions && !code.starts_with('}') {
            old_cols
        } else if continuation {
            (anchor.1 as i64 + old_cols as i64 - anchor.0 as i64).max(0) as usize
        } else if code.is_empty()
            && !started_in_block_comment
            && (paren_depth > 0 || prev_continues || wrapped_opener_open || next_is_chain)
        {
            // A comment inside a call, a wrapped header or a call chain takes
            // the position of the code line below it.
            let next_old = next_code_line(&all_lines, line_index)
                .map_or(anchor.0, |next| leading_columns(next, options.tab_size));
            (anchor.1 as i64 + next_old as i64 - anchor.0 as i64).max(0) as usize
        } else {
            level_cols
        };
        if !continuation && !code.is_empty() && !started_in_block_comment {
            anchor = (old_cols, print_cols);
        }
        let output_line = if started_in_block_comment {
            line.trim_end()
        } else {
            if options.insert_spaces {
                result.push_str(&" ".repeat(print_cols));
            } else {
                result.push_str(&"\t".repeat(print_cols / options.tab_size.max(1)));
                result.push_str(&" ".repeat(print_cols % options.tab_size.max(1)));
            }
            trimmed
        };
        result.push_str(output_line);
        result.push('\n');

        if !code.is_empty() {
            if in_property_value {
                after_property_else = property_value && code_lower == "else";
            } else if block_stack.is_empty() && paren_depth == 0 {
                let statement = code.rsplit('{').next().unwrap_or_default().trim();
                in_property_value = is_property_opener(statement);
                in_permissions =
                    in_property_value && first_word(statement).eq_ignore_ascii_case("permissions");
            }
            if paren_depth_after(paren_depth, &code) == 0 && (code.ends_with([';', '{', '}'])) {
                in_property_value = false;
                in_permissions = false;
                after_property_else = false;
            }

            if wrapped_close {
                wrapped_opener_open = false;
            } else if !continuation
                && !wrapped_opener_open
                && !in_property_value
                && !property_branch
                && starts_wrapped_opener(&code_lower)
                && paren_depth_after(paren_depth, &code) == 0
            {
                wrapped_opener_open = true;
            }
            prev_continues = ends_with_operator(&code_lower);
        }

        // Keep count of the `if` statements in the innermost case's open
        // branch that a later `else` could belong to. An `if` inside a
        // `begin` block of the branch does not count: the block ends first.
        if case_stack.len() == case_frames_at_start {
            if let Some(frame) = case_stack.last_mut().filter(|frame| frame.begin_depth == 0) {
                let (pairs_else, opens_if) = else_and_if(&code_lower);
                if pairs_else {
                    frame.open_ifs = (frame.open_ifs - 1).max(0);
                }
                if opens_if {
                    frame.open_ifs += 1;
                }
            }
        }

        if resume_else_body {
            indent_level += 1;
        }

        let net_parens = count_net_parens(&code);
        if net_parens > 0 && paren_depth == 0 {
            // Opening parens on this line — indent continuation lines
            indent_level += 1;
            paren_depth += net_parens;
        } else if net_parens > 0 {
            paren_depth += net_parens;
        } else if net_parens < 0 {
            let old_depth = paren_depth;
            paren_depth = (paren_depth + net_parens).max(0);
            if old_depth > 0 && paren_depth == 0 {
                // Parens fully closed — remove continuation indent
                indent_level = (indent_level - 1).max(0);
            }
        }

        // If inside open parens, skip all other indent logic for this line
        if paren_depth > 0 {
            continue;
        }

        // property-assignment continuations. A non-comment line that
        // ends with `,` outside any parens starts (or stays in) a
        // continuation — the following line(s) indent one extra level until
        // the `;` terminator. Trailing commas outside parens are not valid
        // in executable AL, so this only fires on multi-line property
        // values (Permissions, TableRelation, CalcFormula, …).
        // A line whose code portion is empty is pure comment (`// …`,
        // `/* … */`, or the opening line of a multi-line block comment).
        let is_comment = code.is_empty();
        if in_property_continuation && (code.ends_with(';') || is_close) {
            indent_level = (indent_level - 1).max(0);
            in_property_continuation = false;
        } else if !in_permissions && !in_property_continuation && !is_comment && code.ends_with(',')
        {
            indent_level += 1;
            in_property_continuation = true;
        }

        // Drain single-stmt stack: if we just wrote a "normal" statement (not a
        // block opener, closer, comment, or another single-stmt opener), pop
        // the stack. Comment-only lines are not executable statements and must
        // not consume single-stmt-depth.
        let opens_case = code_lower.starts_with("case ") && code_lower.ends_with(" of");
        let is_block_opener = code.ends_with('{')
            || code_lower == "begin"
            || code_lower.ends_with(" begin")
            || opens_var
            || code_lower == "repeat"
            || opens_case;
        let is_single_stmt_opener = is_single_statement_opener(&code_lower) || wrapped_close;

        if !slots.is_empty()
            && !is_block_opener
            && !is_close
            && !is_comment
            && !is_single_stmt_opener
            && !is_case_label
            && !starts_else
            && !prev_continues
            && !wrapped_opener_open
        {
            // This line consumed one single-statement slot. Without a `;` an
            // `else` can still follow, so the release waits for the next line.
            if code.ends_with(';') {
                indent_level = (indent_level - slots.len() as i32).max(0);
                slots.clear();
            } else if !continuation {
                deferred_stmt = true;
            }
        }

        // Close the innermost block and give back the slot it suspended.
        let mut carried = 0;
        let closes_end = is_close && code_lower != "}";
        if closes_end || is_until {
            // Unbalanced source (half-typed code, a stray `until`) must not
            // take a slot from a block of the other kind.
            let wanted = if is_until {
                BlockKind::Repeat
            } else {
                BlockKind::Begin
            };
            if block_stack.last().is_some_and(|(kind, _)| *kind == wanted) {
                let (_, saved) = block_stack.pop().unwrap_or((wanted, 0));
                if saved > 0 {
                    if is_until || code_lower.ends_with(';') {
                        indent_level = (indent_level - saved).max(0);
                    } else if code_lower.ends_with(" begin") {
                        carried = saved;
                    } else {
                        pending_else = saved;
                    }
                }
            }
        }
        // A new block takes the pending slot with it.
        let opens_block = code_lower == "begin"
            || code_lower.ends_with(" begin")
            || code_lower == "repeat"
            || opens_case;
        if opens_block {
            let mut saved = carried + slots.len() as i32;
            slots.clear();
            if starts_else {
                saved += pending_else;
                pending_else = 0;
            }
            let kind = if code_lower == "repeat" {
                BlockKind::Repeat
            } else {
                BlockKind::Begin
            };
            block_stack.push((kind, saved));
        }

        // `end else` and `end else if ... then` on one line: the statement
        // after the `else` sits one level in, like after a bare `else`.
        if is_close && !code_lower.ends_with(" begin") {
            let after_end = code_lower.strip_prefix("end").map_or("", str::trim_start);
            let bare_else = after_end == "else";
            if bare_else || after_end.starts_with("else if ") || after_end.starts_with("else if(") {
                indent_level += 1;
                for _ in 0..pending_else {
                    slots.push(Slot {
                        is_if: true,
                        in_else: false,
                    });
                }
                slots.push(Slot {
                    is_if: true,
                    in_else: bare_else,
                });
                pending_else = 0;
            }
        }

        if code.ends_with('{') {
            indent_level += 1;
        } else if code_lower == "begin" || code_lower.ends_with(" begin") {
            indent_level += 1;
            if let Some(frame) = case_stack.last_mut() {
                frame.begin_depth += 1;
            }
        } else if opens_var {
            indent_level += 1;
            in_var_section = true;
        } else if code_lower == "repeat" {
            indent_level += 1;
        } else if starts_else {
            // `else` without `begin` on same line — next stmt is single-stmt
            if !code_lower.ends_with(" begin") {
                indent_level += 1;
                if let Some(frame) = case_stack
                    .last_mut()
                    .filter(|_| is_case_else && code_lower == "else")
                {
                    // A case `else` can hold several statements, each one
                    // level under it, like a branch body.
                    frame.in_body = true;
                    frame.after_bare_else = true;
                } else {
                    let else_if = code_lower.strip_prefix("else").is_some_and(|rest| {
                        let rest = rest.trim_start();
                        rest.starts_with("if ") || rest.starts_with("if(")
                    });
                    for _ in 0..pending_else {
                        slots.push(Slot {
                            is_if: true,
                            in_else: false,
                        });
                    }
                    slots.push(Slot {
                        is_if: true,
                        in_else: !else_if,
                    });
                    pending_else = 0;
                }
            }
        } else if opens_case {
            indent_level += 1;
            case_stack.push(CaseFrame::default());
        }

        // Case labels: indent the body after a label (separate from single-stmt)
        if is_case_label {
            indent_level += 1;
            if let Some(frame) = case_stack.last_mut() {
                frame.in_body = true;
                frame.open_ifs = 0;
            }
        }

        // Single-statement openers: if...then, for...do, while...do, with...do
        // Only when not followed by `begin` on the same line
        if is_single_stmt_opener && !code_lower.ends_with(" begin") {
            indent_level += 1;
            slots.push(Slot {
                is_if: code_lower.starts_with("if ") || code_lower.starts_with("if("),
                in_else: false,
            });
        }

        // A `;` outside any `begin` block of the branch ends the branch's
        // statement, and with it every `if` still waiting for an `else`.
        if code.ends_with(';') {
            if let Some(frame) = case_stack.last_mut().filter(|frame| frame.begin_depth == 0) {
                frame.open_ifs = 0;
            }
        }
    }

    if !result.ends_with('\n') {
        result.push('\n');
    }

    // The pass order is significant for idempotence: normalize procedure gaps,
    // then wrap long properties. The brace merge and the property sort already
    // ran ahead of the indentation pass.
    let result = normalize_blank_lines_between_procedures(result, options);
    let result = if keep_line_count {
        result
    } else {
        wrap_long_property_lines(result, options)
    };
    // Casing runs last, on the final layout, so the parse sees the real tokens.
    let result = apply_keyword_casing(result, &options.keyword_casing);

    if uses_crlf {
        result.replace('\n', "\r\n")
    } else {
        result
    }
}

/// A line of the form `<label>:` as it appears in a `case` statement.
fn is_case_label_code(label_code: &str) -> bool {
    label_code.ends_with(':')
        && !label_code.ends_with("::")
        // The colon must directly follow the last non-space character, with
        // no `;` before it (outside string literals). A comma is allowed:
        // `Level::Silver, Level::None:` lists several values for one branch.
        && !contains_char_outside_strings(label_code.trim_end_matches(':'), &[';'])
        // `case true of` takes expression labels such as `(A = 1) and (B = 2):`
        // or `Kind::Quote.AsInteger():`. A trailing `:` after an unbalanced
        // `(` is not a label.
        && count_net_parens(label_code.trim_end_matches(':')) == 0
        && !label_code.contains(":=")
}

fn first_word(code: &str) -> &str {
    code.split(|c: char| !c.is_alphanumeric() && c != '_')
        .next()
        .unwrap_or_default()
}

fn is_var_header(code: &str) -> bool {
    code == "var" || code.split_whitespace().eq(["protected", "var"])
}

fn starts_member(code: &str) -> bool {
    code.starts_with('[')
        || is_var_header(code)
        || matches!(
            code.split_whitespace().next(),
            Some("procedure" | "local" | "internal" | "protected" | "trigger")
        )
}

/// The next line after `index` that is not blank, a `//` comment or a
/// directive at column 0.
fn next_code_line<'a>(lines: &[&'a str], index: usize) -> Option<&'a str> {
    lines[index + 1..].iter().copied().find(|line| {
        let t = line.trim();
        !t.is_empty() && !t.starts_with("//") && !is_column_zero_directive(t)
    })
}

/// Leading whitespace of `line` in columns, a tab counting `tab_size`.
fn leading_columns(line: &str, tab_size: usize) -> usize {
    line.chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .map(|c| if c == '\t' { tab_size } else { 1 })
        .sum()
}

fn paren_depth_after(depth: i32, code: &str) -> i32 {
    (depth + count_net_parens(code)).max(0)
}

/// The word `then` or `do` outside string literals, last on the line or
/// followed by `begin`.
fn ends_with_then_or_do(code_lower: &str) -> bool {
    let trimmed = code_lower.trim_end();
    let trimmed = trimmed
        .strip_suffix(" begin")
        .map_or(trimmed, str::trim_end);
    trimmed == "then"
        || trimmed == "do"
        || trimmed.ends_with(" then")
        || trimmed.ends_with(" do")
        || trimmed.ends_with(")then")
        || trimmed.ends_with(")do")
}

/// A line that starts an `if`, `while`, `for`, `with` or `foreach` header and
/// has no `then`/`do` of its own yet.
fn starts_wrapped_opener(code_lower: &str) -> bool {
    let starts = [
        "if ", "if(", "while ", "while(", "for ", "with ", "foreach ",
    ]
    .iter()
    .any(|p| code_lower.starts_with(p));
    starts
        && !contains_word_outside_strings(code_lower, "then")
        && !contains_word_outside_strings(code_lower, "do")
}

fn contains_word_outside_strings(code_lower: &str, word: &str) -> bool {
    let mut in_string = false;
    let mut in_quoted_name = false;
    let bytes = code_lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\'' if !in_quoted_name => in_string = !in_string,
            b'"' if !in_string => in_quoted_name = !in_quoted_name,
            _ if in_string || in_quoted_name => {}
            _ if bytes[i..].starts_with(word.as_bytes()) => {
                let before_ok = i == 0 || !is_word_byte(bytes[i - 1]);
                let after = i + word.len();
                let after_ok = after >= bytes.len() || !is_word_byte(bytes[after]);
                if before_ok && after_ok {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// The line ends in a binary operator, so its statement goes on below.
fn ends_with_operator(code_lower: &str) -> bool {
    let t = code_lower.trim_end();
    ["+", "-", "*", "/", "=", "<", ">", "<>", "<=", ">=", ":="]
        .iter()
        .any(|op| t.ends_with(op))
        && !t.ends_with("::")
        || ["and", "or", "xor", "not", "in", "div", "mod"]
            .iter()
            .any(|w| t == *w || t.ends_with(&format!(" {w}")))
}

/// `#pragma`, `#if`, `#else`, `#elif`, `#endif`, `#define` and `#undef` lines.
/// Microsoft's formatter keeps `#region` and `#endregion` at code level.
fn is_column_zero_directive(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix('#') else {
        return false;
    };
    let word: String = rest
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(
        word.as_str(),
        "pragma" | "if" | "else" | "elif" | "endif" | "define" | "undef"
    )
}

/// Delegates to the crate-level `count_net_delimiters` which skips string literals.
fn count_net_parens(line: &str) -> i32 {
    crate::count_net_delimiters(line, '(', ')')
}

/// Single-statement openers are loaded from `tree-sitter-al/data/single_stmt_openers.json`
/// via [`crate::language_data::single_stmt_openers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    /// `begin ... end` and `case ... end`.
    Begin,
    /// `repeat ... until`.
    Repeat,
}

/// A single-statement opener (`if`, `for`, `while`, `with`, `foreach`, or an
/// `else`) whose statement has not ended yet. Each one holds one indent level.
#[derive(Debug, Clone, Copy)]
struct Slot {
    /// The opener is an `if` (or an `else` that opens an `if`), the only
    /// kind an `else` can pair with.
    is_if: bool,
    /// The slot is already in its `else` branch.
    in_else: bool,
}

/// The branch state of one open `case` statement.
#[derive(Debug, Default)]
struct CaseFrame {
    /// A label line or a bare case `else` line opened a branch body one
    /// level under it.
    in_body: bool,
    /// `begin` blocks open inside this case and outside any case nested in
    /// it, including one opened on a label line (`1: begin`). An `end` at 0
    /// closes the case itself.
    begin_depth: i32,
    /// `if` statements in the open branch that a later `else` could still
    /// belong to. An `else` at 0 is the case's own.
    open_ifs: i32,
    /// The last code line was the case's bare `else`.
    after_bare_else: bool,
    /// A `begin` block on the line after the bare `else` is open. It sits at
    /// the `else`'s level, one level left of the `else`'s body.
    else_block_open: bool,
}

/// Whether a line's `else` pairs with an earlier `if`, and whether the line
/// opens an `if` that a later `else` could pair with. `end else if A then`
/// does both.
fn else_and_if(code_lower: &str) -> (bool, bool) {
    let rest = code_lower
        .strip_prefix("end ")
        .map_or(code_lower, str::trim_start);
    let (pairs_else, rest) = match rest.strip_prefix("else") {
        Some(after) if after.is_empty() || after.starts_with(' ') => (true, after.trim_start()),
        _ => (false, rest),
    };
    let opens_if = rest == "if" || rest.starts_with("if ") || rest.starts_with("if(");
    (pairs_else, opens_if)
}

/// `if B then begin`, `while B do begin`: an opener whose statement is the
/// block it opens on the same line.
fn opener_with_begin(trimmed_lower: &str) -> bool {
    trimmed_lower
        .strip_suffix(" begin")
        .is_some_and(is_single_statement_opener)
}

fn is_single_statement_opener(trimmed_lower: &str) -> bool {
    crate::language_data::single_stmt_openers().iter().any(|o| {
        trimmed_lower.starts_with(o.prefix.as_str()) && trimmed_lower.ends_with(o.suffix.as_str())
    })
}

// Post-processing passes operate on the fully formatted text and take the
// buffer by value so callers can chain them without cloning.

#[cfg(test)]
mod tests {
    use super::format_al;
    use crate::formatting::{BlankLinesBetweenProcedures, FormatOptions};

    fn fmt(text: &str) -> String {
        format_al(text, &FormatOptions::default())
    }

    /// `Größe` puts a two byte character on an `if` line. The scan for
    /// `then` used to slice the line at every byte index and panicked inside
    /// the `ö`.
    #[test]
    fn wrapped_opener_handles_non_ascii_identifier() {
        let text = "codeunit 50100 T\n{\n    procedure P()\n    var\n        Größe: Integer;\n    begin\n        if Größe > 0 then\n            exit;\n    end;\n}\n";
        let formatted = fmt(text);
        assert_eq!(indent_of(&formatted, "if Größe > 0 then"), "        ");
        assert_eq!(indent_of(&formatted, "exit;"), "            ");
    }

    #[test]
    fn wrapped_opener_handles_nbsp() {
        let text = "codeunit 50100 T\n{\n    procedure P()\n    begin\n        if X >\u{a0}0 then\n            exit;\n    end;\n}\n";
        let formatted = fmt(text);
        assert_eq!(indent_of(&formatted, "exit;"), "            ");
    }

    /// The leading whitespace of the first line of `formatted` that reads
    /// `code` once trimmed.
    fn indent_of<'a>(formatted: &'a str, code: &str) -> &'a str {
        let line = formatted
            .lines()
            .find(|line| line.trim() == code)
            .unwrap_or_else(|| panic!("no line `{code}` in\n{formatted}"));
        &line[..line.len() - line.trim_start().len()]
    }

    /// A block that is itself the statement of a single-statement opener:
    /// `if R.FindSet() then repeat ... until`, `if A then if B then begin
    /// ... end else begin ... end;`, a `case` under `if`, a `repeat` inside
    /// a `while` under a `for`. The first statement inside the block used to
    /// consume the outer opener's indent, shifting the rest of the block, and
    /// its `until`/`end`, out one level.
    #[test]
    fn a_block_under_a_single_statement_opener_keeps_its_indentation() {
        let formatted = include_str!("testdata/nested_single_statements.al");
        assert_eq!(fmt(formatted), formatted, "already formatted input changed");
        let flat: String = formatted
            .lines()
            .map(|line| format!("{}\n", line.trim_start()))
            .collect();
        assert_eq!(fmt(&flat), formatted, "flat input formatted differently");
    }

    /// Expected outputs in `testdata/ms_*.al` are Microsoft's formatter output
    /// (al-msfmt, `Formatter.Format`) for small synthetic inputs. The text
    /// must come back byte for byte and a second run must not change it.
    /// Fixtures marked `flat` also hold when every indent is removed first.
    fn assert_matches_microsoft(expected: &str, flat_input_works: bool) {
        assert_eq!(fmt(expected), expected, "Microsoft-formatted input changed");
        assert_eq!(fmt(&fmt(expected)), expected, "second run changed the text");
        if flat_input_works {
            let flat: String = expected
                .lines()
                .map(|line| format!("{}\n", line.trim_start()))
                .collect();
            assert_eq!(fmt(&flat), expected, "flat input formatted differently");
        }
    }

    #[test]
    fn directives_stay_at_column_zero_except_regions() {
        assert_matches_microsoft(include_str!("testdata/ms_directives.al"), true);
    }

    #[test]
    fn a_conditional_table_relation_keeps_the_property_indent() {
        assert_matches_microsoft(include_str!("testdata/ms_conditional_relations.al"), true);
        assert_matches_microsoft(include_str!("testdata/ms_relation_filters.al"), false);
    }

    /// A field with a two line `TableRelation`, then a doc comment above a
    /// directive block. The second line used to open an `if` header that no
    /// `then` closed, so the rest of the file moved with that line and the
    /// comment moved four columns on every run.
    fn relation_before_directives(relation: &str, directives: &str) -> String {
        format!(
            "table 50100 Probe\n{{\n    fields\n    {{\n        field(1; Choice; Boolean) {{ }}\n        \
             field(2; LinkCode; Code[20])\n        {{\n{relation}        }}\n        \
             /// <summary>Example\n{directives}        field(3; Tracking; Text[50]) {{ }}\n    }}\n    \
             keys {{ key(PK; Choice) {{ }} }}\n}}\n"
        )
    }

    #[test]
    fn a_comment_after_the_equals_sign_moves_with_the_first_relation_branch() {
        let src = relation_before_directives(
            "            TableRelation =\n// Choose the table.\nif (Choice = const(true)) Customer\nelse\nVendor;\n",
            "",
        );
        let once = fmt(&src);
        assert_eq!(indent_of(&once, "// Choose the table."), "            ");
        assert_eq!(fmt(&once), once);
    }

    #[test]
    fn a_comment_above_a_directive_stays_with_the_field_after_a_table_relation() {
        const WRAPPED: &str = "            TableRelation = if (Choice = const(true)) Customer\n            else\n            if (Choice = const(false)) Vendor;\n";
        const ONE_LINE: &str = "            TableRelation = if (Choice = const(true)) Customer else if (Choice = const(false)) Vendor;\n";
        const UNCONDITIONAL_END: &str = "            TableRelation = if (Choice = const(true)) Customer\n            else\n            Vendor;\n";
        const DIRECTIVES: &str = "#if not CLEAN27\n#pragma warning disable AS0086\n#endif\n";
        for (relation, directives) in [
            (WRAPPED, DIRECTIVES),
            (WRAPPED, ""),
            (ONE_LINE, DIRECTIVES),
            (UNCONDITIONAL_END, DIRECTIVES),
        ] {
            let text = relation_before_directives(relation, directives);
            assert_eq!(fmt(&text), text);
            let flat: String = text
                .lines()
                .map(|line| format!("{}\n", line.trim_start()))
                .collect();
            assert_eq!(fmt(&flat), text, "flat input formatted differently");
        }
    }

    /// The branch that no build compiles and the text in quotes hold words
    /// that look like the start of a statement or a property.
    #[test]
    fn inactive_text_and_strings_keep_their_content() {
        let text = "\
table 50100 Probe
{
    fields
    {
        field(1; Choice; Boolean) { }
        field(2; LinkCode; Code[20])
        {
            Caption = 'if  (A)   else; {  B =  ';
#if OLDLAYOUT
            TableRelation = IF (Choice=CONST(true))   Customer
            else
            if (Choice=const(false))   \"My  Vendor;\";
#endif
            TableRelation = if (Choice = const(true)) \"Cust;  {A =\"
            else
            if (Choice = const(false)) Vendor;
            Description = 'x';
        }
    }
}
";
        assert_eq!(fmt(text), text);
    }

    #[test]
    fn call_chain_lines_keep_the_statement_indent() {
        assert_matches_microsoft(include_str!("testdata/ms_call_chains.al"), false);
    }

    #[test]
    fn continuation_lines_move_with_their_statement() {
        assert_matches_microsoft(include_str!("testdata/ms_continuation_offsets.al"), false);
    }

    #[test]
    fn else_bodies_sit_one_level_in() {
        assert_matches_microsoft(include_str!("testdata/ms_else_bodies.al"), true);
    }

    #[test]
    fn case_label_bodies_sit_one_level_in() {
        assert_matches_microsoft(include_str!("testdata/ms_case_bodies.al"), true);
    }

    #[test]
    fn wrapped_if_bodies_sit_one_level_in() {
        assert_matches_microsoft(include_str!("testdata/ms_wrapped_if.al"), true);
    }

    #[test]
    fn nested_else_case_and_wrapped_headers_match_microsoft() {
        assert_matches_microsoft(include_str!("testdata/ms_nested_mix.al"), false);
    }

    #[test]
    fn test_basic_codeunit() {
        let input = r#"codeunit 50100 Test
{
procedure DoSomething()
begin
Message('Hello');
end;
}"#;
        let expected = r#"codeunit 50100 Test
{
    procedure DoSomething()
    begin
        Message('Hello');
    end;
}
"#;
        assert_eq!(fmt(input), expected);
    }

    #[test]
    fn preserves_crlf_line_endings() {
        let input = "codeunit 50100 Test\r\n{\r\n}\r\n";
        let output = fmt(input);
        assert_eq!(output, input);
        assert!(!output.replace("\r\n", "").contains('\n'));
    }

    #[test]
    fn test_if_then_single_statement() {
        let input = r#"codeunit 50100 Test
{
procedure DoSomething()
begin
if x > 0 then
Message('positive');
Message('always');
end;
}"#;
        let expected = r#"codeunit 50100 Test
{
    procedure DoSomething()
    begin
        if x > 0 then
            Message('positive');
        Message('always');
    end;
}
"#;
        assert_eq!(fmt(input), expected);
    }

    #[test]
    fn test_if_then_begin_end() {
        let input = r#"codeunit 50100 Test
{
procedure DoSomething()
begin
if x > 0 then begin
Message('a');
Message('b');
end;
end;
}"#;
        let expected = r#"codeunit 50100 Test
{
    procedure DoSomething()
    begin
        if x > 0 then begin
            Message('a');
            Message('b');
        end;
    end;
}
"#;
        assert_eq!(fmt(input), expected);
    }

    #[test]
    fn test_var_section() {
        let input = r#"codeunit 50100 Test
{
procedure DoSomething()
var
x: Integer;
y: Text;
begin
x := 42;
end;
}"#;
        let expected = r#"codeunit 50100 Test
{
    procedure DoSomething()
    var
        x: Integer;
        y: Text;
    begin
        x := 42;
    end;
}
"#;
        assert_eq!(fmt(input), expected);
    }

    #[test]
    fn test_blank_line_drains_single_stmt() {
        let input = "codeunit 50100 Test\n{\nprocedure DoSomething()\nbegin\nif x > 0 then\n\nMessage('after blank');\nend;\n}";
        let expected = "codeunit 50100 Test\n{\n    procedure DoSomething()\n    begin\n        if x > 0 then\n\n        Message('after blank');\n    end;\n}\n";
        // A blank line drains the pending single statement slot, so `Message`
        // lands at the `if`'s own level.
        assert_eq!(fmt(input), expected);
    }

    /// `if A then if B then begin ... end` is the last statement of the
    /// procedure, where AL lets the block's `end` go without a `;`. An
    /// `else` could still follow that `end`, so the formatter holds the
    /// outer `if`'s indent until it reads the next line. That line is the
    /// procedure's `end;`, so the indent is given back and `end;` sits at
    /// the procedure's level.
    #[test]
    fn end_without_semicolon_defers_its_slot_until_the_next_line_is_not_else() {
        let input = "codeunit 50100 Test\n{\nprocedure DoSomething()\nbegin\nif A then\nif B then begin\nMessage('a');\nend\nend;\n}";
        let expected = "codeunit 50100 Test\n{\n    procedure DoSomething()\n    begin\n        if A then\n            if B then begin\n                Message('a');\n            end\n    end;\n}\n";
        assert_eq!(fmt(input), expected);
    }

    /// `if x > 0 then` with its `begin` on the next line. A `begin` on its
    /// own line after an opener takes the opener's level, so `begin`, the
    /// block's `end;` and the statement after the block sit at the `if`'s
    /// level, and the statement inside the block sits one level deeper.
    #[test]
    fn a_begin_on_its_own_line_takes_the_level_of_its_opener() {
        let input = "codeunit 50100 Test\n{\nprocedure DoSomething()\nbegin\nif x > 0 then\nbegin\nMessage('a');\nend;\nMessage('b');\nend;\n}";
        let expected = "codeunit 50100 Test\n{\n    procedure DoSomething()\n    begin\n        if x > 0 then\n        begin\n            Message('a');\n        end;\n        Message('b');\n    end;\n}\n";
        assert_eq!(fmt(input), expected);
    }

    #[test]
    fn a_trailing_global_var_section_is_separated_from_the_previous_procedure() {
        for header in ["var", "protected var"] {
            for (gap, expected) in [
                ("", "\n"),
                ("\n", "\n"),
                ("\n\n", "\n\n"),
                ("    // Globals\n", "    // Globals\n"),
            ] {
                let input = format!(
                    "codeunit 50120 Demo\n{{\n    procedure P()\n    begin\n    end;\n{gap}    {header}\n        Last: Integer;\n}}\n"
                );
                let output = format_al(&input, &FormatOptions::default());
                assert_eq!(
                    output,
                    input.replace(
                        &format!("end;\n{gap}    {header}"),
                        &format!("end;\n{expected}    {header}"),
                    )
                );
                assert_eq!(format_al(&output, &FormatOptions::default()), output);
            }
        }
    }

    #[test]
    fn var_section_ends_at_a_local_procedure() {
        let input =
            "codeunit 50100 Test\n{\nvar\nx: Integer;\nlocal procedure Foo()\nbegin\nend;\n}";
        let expected = "codeunit 50100 Test\n{\n    var\n        x: Integer;\n    local procedure Foo()\n    begin\n    end;\n}\n";
        assert_eq!(fmt(input), expected);
    }

    #[test]
    fn var_section_ends_at_an_internal_procedure() {
        let input =
            "codeunit 50100 Test\n{\nvar\nx: Integer;\ninternal procedure Foo()\nbegin\nend;\n}";
        let expected = "codeunit 50100 Test\n{\n    var\n        x: Integer;\n    internal procedure Foo()\n    begin\n    end;\n}\n";
        assert_eq!(fmt(input), expected);
    }

    #[test]
    fn var_section_ends_at_a_protected_procedure() {
        let input =
            "codeunit 50100 Test\n{\nvar\nx: Integer;\nprotected procedure Foo()\nbegin\nend;\n}";
        let expected = "codeunit 50100 Test\n{\n    var\n        x: Integer;\n    protected procedure Foo()\n    begin\n    end;\n}\n";
        assert_eq!(fmt(input), expected);
    }

    #[test]
    fn var_section_ends_at_a_trigger() {
        let input = "codeunit 50100 Test\n{\nvar\nx: Integer;\ntrigger OnRun()\nbegin\nend;\n}";
        let expected = "codeunit 50100 Test\n{\n    var\n        x: Integer;\n    trigger OnRun()\n    begin\n    end;\n}\n";
        assert_eq!(fmt(input), expected);
    }

    /// An object-level `var` section with no procedure body, closed directly
    /// by the object's own closing brace instead of by a `begin`.
    #[test]
    fn object_level_var_section_closed_directly_by_the_closing_brace() {
        let input = "codeunit 50100 Test\n{\nvar\nx: Integer;\n}";
        let expected = "codeunit 50100 Test\n{\n    var\n        x: Integer;\n}\n";
        assert_eq!(fmt(input), expected);
    }

    /// A variable declaration split after its colon: `Total:` on one line
    /// and `Decimal;` on the next. The first line ends in a colon, but no
    /// `case` is open, so it is not a case label and the type line stays at
    /// the declaration's level instead of taking a branch's indent.
    #[test]
    fn a_declaration_split_after_its_colon_is_not_a_case_label() {
        let input = "codeunit 50100 Test\n{\nprocedure DoSomething()\nvar\nTotal:\nDecimal;\nbegin\nend;\n}";
        let expected = "codeunit 50100 Test\n{\n    procedure DoSomething()\n    var\n        Total:\n        Decimal;\n    begin\n    end;\n}\n";
        assert_eq!(fmt(input), expected);
    }

    /// Text mid-edit: `Total:` below a `case` whose one branch is a `begin`
    /// block closed by `end` with no `;`. Inside a procedure body the only AL
    /// lines that end in a colon are case labels, so text mid-edit is the one
    /// way to see that the case closed. The guarantee for such text: the
    /// case's `end;` closes the case, so `Total:` is not taken for a case
    /// label and the line below it keeps its level, and a second pass leaves
    /// the text unchanged.
    #[test]
    fn a_line_ending_in_a_colon_after_a_case_with_a_branch_is_not_a_case_label() {
        let once = fmt("codeunit 50100 Test\n{\nprocedure DoSomething()\nbegin\ncase X of\n1:\nbegin\nMessage('a');\nend\nend;\nTotal:\nMessage('after');\nend;\n}");
        assert_eq!(fmt(&once), once, "a second pass changed the text");
        assert_eq!(
            indent_of(&once, "Message('after');"),
            indent_of(&once, "Total:"),
            "the line after `Total:` took a branch's indent\n{once}"
        );
    }

    /// Text mid-edit: `Total:` below a `case` with no branches whose `end;`
    /// shares its line with the next statement, `end; Y := 1;`. The case and
    /// that line are valid AL. Inside a procedure body only a case label
    /// ends in a colon, so `Total:` is the one way to see that the case
    /// closed. The guarantee: a line that starts with `end;` closes the case
    /// even when more code follows it, so `Total:` is not taken for a case
    /// label and the line below it keeps its level, and a second pass leaves
    /// the text unchanged.
    #[test]
    fn a_line_ending_in_a_colon_after_an_empty_case_is_not_a_case_label() {
        let once = fmt("codeunit 50100 Test\n{\nprocedure DoSomething()\nbegin\ncase X of\nend; Y := 1;\nTotal:\nMessage('after');\nend;\n}");
        assert_eq!(fmt(&once), once, "a second pass changed the text");
        assert_eq!(
            indent_of(&once, "Message('after');"),
            indent_of(&once, "Total:"),
            "the line after `Total:` took a branch's indent\n{once}"
        );
    }

    /// `if x > 0 then Message('a');` on one line. A line opens a single
    /// statement only when it starts with an opener keyword and ends in
    /// ` then` or ` do`. This one starts with `if ` and ends in the call, so
    /// it is a whole statement and the next statement stays at the `if`'s
    /// level.
    #[test]
    fn an_if_with_its_statement_on_the_same_line_does_not_indent_the_next_line() {
        let input = "codeunit 50100 Test\n{\nprocedure DoSomething()\nbegin\nif x > 0 then Message('a');\nMessage('b');\nend;\n}";
        let expected = "codeunit 50100 Test\n{\n    procedure DoSomething()\n    begin\n        if x > 0 then Message('a');\n        Message('b');\n    end;\n}\n";
        assert_eq!(fmt(input), expected);
    }

    /// A `case` branch whose statement is `if A then if B then begin ...
    /// end`, then `;` and the case's `else`. The `;` finishes the branch, so
    /// `end;` gives back the outer `if`'s indent on its own line, and the
    /// `else` sits where it sits after a branch that is a single call. After
    /// an `end` with no `;` the `else` would belong to `if B`, which is why
    /// the formatter holds the indent there. The test compares the two
    /// layouts, so it holds whatever column the formatter gives a case's
    /// `else`.
    #[test]
    fn an_end_with_a_semicolon_gives_back_the_outer_if_indent_at_once() {
        let nested = fmt("codeunit 50100 Test\n{\nprocedure DoSomething()\nbegin\ncase X of\n1:\nif A then\nif B then begin\nMessage('a');\nend;\nelse\nMessage('b');\nend;\nend;\n}");
        let single = fmt("codeunit 50100 Test\n{\nprocedure DoSomething()\nbegin\ncase X of\n1:\nMessage('a');\nelse\nMessage('b');\nend;\nend;\n}");
        assert_eq!(
            indent_of(&nested, "else"),
            indent_of(&single, "else"),
            "the case's `else` moved after a nested block\n{nested}"
        );
    }

    #[test]
    fn test_case_statement() {
        let input = r#"codeunit 50100 Test
{
procedure DoSomething()
begin
case x of
1:
Message('one');
2:
Message('two');
end;
end;
}"#;
        let expected = r#"codeunit 50100 Test
{
    procedure DoSomething()
    begin
        case x of
            1:
                Message('one');
            2:
                Message('two');
        end;
    end;
}
"#;
        assert_eq!(fmt(input), expected);
    }

    /// A branch listing several values was indented as a continuation of
    /// the previous branch's statement.
    #[test]
    fn a_case_label_with_several_values_is_a_label() {
        let input = r#"codeunit 50100 Test
{
procedure DoSomething()
begin
case Level of
Level::Gold:
Names.Add('gold');
Level::Silver, Level::None:
Names.Add('other');
end;
end;
}"#;
        let expected = r#"codeunit 50100 Test
{
    procedure DoSomething()
    begin
        case Level of
            Level::Gold:
                Names.Add('gold');
            Level::Silver, Level::None:
                Names.Add('other');
        end;
    end;
}
"#;
        assert_eq!(fmt(input), expected);
    }

    /// Formats `expected` once as it stands and once with every line's
    /// indentation removed, and requires both runs to give `expected`.
    fn assert_layout(expected: &str) {
        assert_eq!(fmt(expected), expected, "already formatted input changed");
        let flat: String = expected
            .lines()
            .map(|line| format!("{}\n", line.trim_start()))
            .collect();
        assert_eq!(fmt(&flat), expected, "flat input formatted differently");
    }

    /// A branch's statement is a `case` with no `begin` around it. The inner
    /// `case` sits one level under its label and its own labels one level
    /// under it. The inner case's first label used to close the outer
    /// branch, which put it and the inner `end;` one level too shallow.
    #[test]
    fn a_case_that_is_a_branch_statement_indents_its_labels_under_it() {
        assert_layout(
            "codeunit 50100 Test
{
    procedure DoSomething()
    begin
        case X of
            1:
                case Y of
                    2:
                        Message('a');
                end;
        end;
    end;
}
",
        );
    }

    /// The same nesting with the inner branch's statement in a `begin` block.
    #[test]
    fn a_nested_case_whose_branch_is_a_begin_block_keeps_its_levels() {
        assert_layout(
            "codeunit 50100 Test
{
    procedure DoSomething()
    begin
        case X of
            1:
                case Y of
                    2:
                        begin
                            Message('a');
                        end;
                    3:
                        Message('b');
                end;
            4:
                Message('c');
        end;
    end;
}
",
        );
    }

    /// A label with `begin` on its own line, `1: begin`. The `end;` closes
    /// that block, so the next label and its statement keep their levels.
    /// That `end;` used to close the whole case, which put `2:` and its
    /// statement on one level. Microsoft's formatter moves `begin` to a line
    /// of its own. This formatter keeps the lines as written and indents the
    /// block the way it indents `if A then begin`.
    #[test]
    fn a_begin_on_a_label_line_is_closed_by_its_own_end() {
        assert_layout(
            "codeunit 50100 Test
{
    procedure DoSomething()
    begin
        case X of
            1: begin
                Message('a');
            end;
            2:
                Message('b');
        end;
        Message('c');
    end;
}
",
        );
    }

    /// A case `else` sits at the level of the case labels and its statement
    /// one level under it. It used to sit at the level of the branch body
    /// above it.
    #[test]
    fn a_case_else_sits_at_the_level_of_the_labels() {
        assert_layout(
            "codeunit 50100 Test
{
    procedure DoSomething()
    begin
        case X of
            1:
                Message('a');
            else
                Message('b');
        end;
    end;
}
",
        );
    }

    /// The same `else` after a branch whose statement is a `begin` block.
    #[test]
    fn a_case_else_after_a_begin_block_sits_at_the_level_of_the_labels() {
        assert_layout(
            "codeunit 50100 Test
{
    procedure DoSomething()
    begin
        case X of
            1:
                begin
                    Message('a');
                end;
            else
                Message('b');
        end;
    end;
}
",
        );
    }

    /// An `else` inside a branch belongs to the branch's `if` while that
    /// `if` has no `else` yet and no `;` has ended it. Branch 3 has no `;`
    /// and no `if`, so the `else` after it is the case's.
    #[test]
    fn an_else_inside_a_case_branch_stays_with_its_if() {
        assert_layout(
            "codeunit 50100 Test
{
    procedure DoSomething()
    begin
        case X of
            1:
                if A then
                    Message('a')
                else
                    Message('b');
            2:
                if A then begin
                    Message('c');
                end
                else if B then
                    Message('d')
                else
                    Message('e');
            3:
                Message('f')
            else
                Message('g');
        end;
    end;
}
",
        );
    }

    /// A case `else` can hold several statements, each one level under it.
    /// `else begin` puts its block's `end;` at the level of the labels. An
    /// inner case's `else` and the outer case's `else` each sit at their own
    /// case's label level.
    #[test]
    fn a_case_else_holds_a_statement_list_or_a_block() {
        assert_layout(
            "codeunit 50100 Test
{
    procedure DoSomething()
    begin
        if A then
            case X of
                1:
                    case Y of
                        2:
                            Message('a');
                        else begin
                            Message('b');
                        end;
                    end;
                else
                    Message('c');
                    Message('d');
            end;
        Message('e');
    end;
}
",
        );
    }

    /// A `begin` on the line after a case's bare `else` takes the `else`'s
    /// level, as it does after an `if`'s `else`. The block's statements and
    /// its `end;` then sit where Microsoft's formatter puts them after it
    /// joins the two lines into `else begin`, and so does `Message('e')`, a
    /// later statement of the `else`: one level under the `else`. A comment
    /// line between `else` and `begin` keeps the level of a statement under
    /// the `else`, as it does after an `if`'s `else`.
    #[test]
    fn a_begin_on_the_line_after_a_case_else_takes_the_else_level() {
        assert_layout(
            "codeunit 50100 Test
{
    procedure DoSomething()
    begin
        if A then
            Message('a')
        else
        begin
            Message('b');
        end;
        case X of
            1:
                Message('c');
            else
                // A comment line is not the `else`'s statement.
            begin
                Message('d');
            end;
                Message('e');
        end;
        Message('f');
    end;
}
",
        );
    }

    #[test]
    fn test_repeat_until() {
        let input = r#"codeunit 50100 Test
{
procedure DoSomething()
begin
repeat
x += 1;
until x > 10;
end;
}"#;
        let expected = r#"codeunit 50100 Test
{
    procedure DoSomething()
    begin
        repeat
            x += 1;
        until x > 10;
    end;
}
"#;
        assert_eq!(fmt(input), expected);
    }

    #[test]
    fn test_nested_if_then() {
        let input = r#"codeunit 50100 Test
{
procedure DoSomething()
begin
if a then
if b then
Message('nested');
end;
}"#;
        let expected = r#"codeunit 50100 Test
{
    procedure DoSomething()
    begin
        if a then
            if b then
                Message('nested');
    end;
}
"#;
        assert_eq!(fmt(input), expected);
    }

    #[test]
    fn test_else_branch() {
        let input = r#"codeunit 50100 Test
{
procedure DoSomething()
begin
if a then
Message('yes')
else
Message('no');
end;
}"#;
        let expected = r#"codeunit 50100 Test
{
    procedure DoSomething()
    begin
        if a then
            Message('yes')
        else
            Message('no');
    end;
}
"#;
        assert_eq!(fmt(input), expected);
    }

    #[test]
    fn test_double_blank_lines_collapsed_when_blank_policy_active() {
        let input = "codeunit 50100 Test\n{\n\n\nprocedure A()\nbegin\nend;\n}";
        let opts = FormatOptions {
            blank_lines_between_procedures: BlankLinesBetweenProcedures::One,
            ..Default::default()
        };
        let result = format_al(input, &opts);
        assert!(!result.contains("\n\n\n"));
    }

    #[test]
    fn test_double_blank_lines_preserved_by_default() {
        // `BlankLinesBetweenProcedures::Preserve` (the default) is documented
        // as a strict no-op: intentional double blank lines must survive.
        let input = "codeunit 50100 Test\n{\n    procedure A()\n    begin\n    end;\n\n\n    procedure B()\n    begin\n    end;\n}\n";
        let result = fmt(input);
        assert_eq!(
            result, input,
            "default options must not collapse blank runs"
        );
    }

    #[test]
    fn test_for_do_single_stmt() {
        let input = r#"codeunit 50100 Test
{
procedure DoSomething()
begin
for i := 1 to 10 do
Message('%1', i);
end;
}"#;
        let expected = r#"codeunit 50100 Test
{
    procedure DoSomething()
    begin
        for i := 1 to 10 do
            Message('%1', i);
    end;
}
"#;
        assert_eq!(fmt(input), expected);
    }

    #[test]
    fn test_while_do_single_stmt() {
        let input = r#"codeunit 50100 Test
{
procedure DoSomething()
begin
while x > 0 do
x -= 1;
end;
}"#;
        let expected = r#"codeunit 50100 Test
{
    procedure DoSomething()
    begin
        while x > 0 do
            x -= 1;
    end;
}
"#;
        assert_eq!(fmt(input), expected);
    }

    #[test]
    fn test_formatter_is_idempotent_on_simple_input() {
        let input = "\
codeunit 50100 Test
{
    procedure Outer()
    var
        x: Integer;
    begin
        if x > 0 then
            Message('yes')
        else
            Message('no');

        for i := 1 to 10 do
            Message(Format(i));
    end;
}
";
        let opts = FormatOptions::default();
        let pass1 = format_al(input, &opts);
        let pass2 = format_al(&pass1, &opts);
        assert_eq!(
            pass1, pass2,
            "second-pass formatting should be a no-op — pass-1 output is\n{pass1}\nand pass-2 is\n{pass2}"
        );
    }

    #[test]
    fn test_multiline_paren_call_is_idempotent() {
        let input = r#"codeunit 50100 Test
{
    procedure DoWork()
    begin
        Foo(
            1,
            2,
            3);
    end;
}
"#;
        let opts = FormatOptions::default();
        let pass1 = format_al(input, &opts);
        let pass2 = format_al(&pass1, &opts);
        assert_eq!(
            pass1, pass2,
            "second-pass formatting of multi-line paren call should be a no-op\n\
             pass1:\n{pass1}\npass2:\n{pass2}"
        );
    }

    #[test]
    fn test_multiline_paren_in_expression_is_idempotent() {
        // Trickier shape: a call inside an if-condition, opening parens on
        // the if line. Whatever pass1 picks, pass2 must match.
        let input = r#"codeunit 50100 Test
{
    procedure DoWork()
    begin
        if MyFunc(
            a,
            b
        ) then
            Message('hit');
    end;
}
"#;
        let opts = FormatOptions::default();
        let pass1 = format_al(input, &opts);
        let pass2 = format_al(&pass1, &opts);
        assert_eq!(pass1, pass2);
    }

    #[test]
    fn protected_variables_and_member_documentation_match_microsoft() {
        let source = r#"page 50100 "Demo Page"
{
    var
        Flag: Boolean;

    protected var
        /// <summary> Shared variable. </summary>
        SharedCode: Code[20];

    /// <summary>
    /// Demo procedure.
    /// </summary>
    procedure RunDemo()
    begin
    end;
}
"#;
        assert_eq!(format_al(source, &FormatOptions::default()), source);
        let left = source
            .lines()
            .map(str::trim_start)
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(format_al(&left, &FormatOptions::default()), source);
    }

    #[test]
    fn permission_columns_and_wrapped_condition_match_microsoft() {
        let source = r#"codeunit 50100 "Demo Runner"
{
    Permissions = tabledata "Demo Item" = r,
                  tabledata "Demo Log" = ri;

    procedure Check(A: Boolean; B: Boolean)
    begin
        if A and
           B
        then
            if B then
                exit;
    end;
}
"#;
        assert_eq!(format_al(source, &FormatOptions::default()), source);
        let split = source.replace("Permissions = ", "Permissions =\n                  ");
        assert_eq!(format_al(&split, &FormatOptions::default()), split);
    }

    #[test]
    fn attribute_after_object_var_and_property_continuation() {
        let input = r#"codeunit 50104 "AUK Data Management Event Subs"
{
    InherentPermissions = x;
    Permissions = tabledata "Warehouse Shipment Header" = rm,
                  tabledata "Warehouse Shipment Line" = r;

    var
        FieldValueCalcHelper: Codeunit "AUK Field Value Calc Helper";

    [EventSubscriber(ObjectType::Table, Database::"Warehouse Shipment Line", OnAfterInsertEvent, '', false, false)]
    local procedure OnAfterWarehouseShipmentLineInsert(var Rec: Record "Warehouse Shipment Line"; RunTrigger: Boolean)
    begin
        if not RunTrigger then
            exit;
    end;
}
"#;
        let opts = FormatOptions::default();
        let pass1 = format_al(input, &opts);

        // The attribute and procedure header sit at member level (4), not
        // var-entry level (8).
        assert!(
            pass1.contains("\n    [EventSubscriber(ObjectType::Table"),
            "attribute must be at member indentation, got:\n{pass1}"
        );
        assert!(
            pass1.contains("\n    local procedure OnAfterWarehouseShipmentLineInsert"),
            "procedure header must be at member indentation, got:\n{pass1}"
        );
        // Microsoft preserves alignment with the first tabledata keyword.
        assert!(
            pass1.contains("\n                  tabledata \"Warehouse Shipment Line\" = r;"),
            "property continuation must keep its alignment, got:\n{pass1}"
        );
        // And the property after the continuation is unaffected.
        assert!(
            pass1.contains("\n    var\n"),
            "var keyword must stay at member level, got:\n{pass1}"
        );

        // Idempotent: formatting the formatted output changes nothing.
        let pass2 = format_al(&pass1, &opts);
        assert_eq!(pass1, pass2, "format must be idempotent");
    }

    // sort_properties
}
