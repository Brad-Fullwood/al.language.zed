//! SQL anti-pattern detection.
//!
//! Detects: FindFirst in loops (N+1), FindSet without filters, Get in loops, CalcFields in loops.

use al_workspace::Workspace;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SqlAntiPattern {
    FindInLoop,
    FindSetWithoutFilters,
    GetInLoop,
    CalcFieldsInLoop,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlPatternViolation {
    pub kind: SqlAntiPattern,
    pub message: String,
    pub object: String,
    pub procedure: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub line: u32,
}

pub fn detect_sql_patterns(
    workspace: &Workspace,
) -> Result<Vec<SqlPatternViolation>, super::WorkspaceQueryError> {
    let sources = crate::workspace_sources::snapshot(workspace)?;
    let mut violations = Vec::new();

    for source in sources {
        let file_path = source.path.to_string_lossy();
        // Per object declaration, not per file: a file may hold several
        // objects, and walking from the root put every one of their findings
        // under the first object's name.
        for (object, node) in source.object_nodes() {
            scan_procedures(
                node,
                &source.text,
                &file_path,
                &object.info.name,
                &mut violations,
            );
        }
    }

    Ok(violations)
}

fn scan_procedures(
    root: tree_sitter::Node,
    source: &str,
    file_path: &str,
    object_name: &str,
    violations: &mut Vec<SqlPatternViolation>,
) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if matches!(node.kind(), "procedure_declaration" | "trigger_declaration") {
            let proc_name = al_syntax::node_name_or(node, source.as_bytes(), "(unknown)");

            // Disabled `#if` branches are blanked, so their calls are not analysed.
            let proc_text = al_syntax::lint::text_without_inactive_code(node, source);
            let start_line = node.start_position().row as u32 + 1;
            analyze_proc_text(
                &proc_text,
                start_line,
                file_path,
                object_name,
                &proc_name,
                violations,
            );
            // Do not recurse into procedure body
            continue;
        }

        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
}

/// One entry of the block-nesting stack used to decide whether a line sits
/// inside a loop.
#[derive(Debug, PartialEq, Eq)]
enum Frame {
    /// An open `begin … end` (or `repeat … until`). `is_loop_body` marks the
    /// block as the body of a `for`/`foreach`/`while`/`repeat`.
    Block { is_loop_body: bool },
    /// A `for … do` / `while … do` whose body is a *single* statement rather
    /// than a `begin … end` block. It stays on the stack for exactly one
    /// statement; the old implementation pushed these and never popped them,
    /// so everything after such a loop was reported as "in loop".
    PendingSingleStatementLoop,
}

fn analyze_proc_text(
    proc_text: &str,
    start_line: u32,
    file_path: &str,
    object_name: &str,
    proc_name: &str,
    violations: &mut Vec<SqlPatternViolation>,
) {
    // Parameters and statements must see the same comments masked. Keep
    // newlines outside the lexer so even a trailing comment preserves rows.
    let mut masked = String::with_capacity(proc_text.len());
    let mut in_block_comment = false;
    for (index, line) in proc_text.split('\n').enumerate() {
        if index != 0 {
            masked.push('\n');
        }
        let (cleaned, next) =
            al_syntax::lint::mask_non_code_keep_quoted_identifiers(line, in_block_comment);
        in_block_comment = next;
        masked.push_str(&cleaned);
    }

    let mut stack: Vec<Frame> = Vec::new();
    // Filters are tracked *per record variable* and per field: a single
    // procedure-wide flag meant `Customer.SetRange(...); Vendor.FindSet();`
    // suppressed the warning for the unrelated `Vendor`. A record stays
    // filtered while its field set is non-empty, so a one-argument
    // `SetRange("No.")` clears only `No.`.
    let mut filtered_records: std::collections::HashMap<String, std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    // A `var` Record parameter keeps the filters its caller set, so an
    // unfiltered-looking `FindSet` on it is not evidence of a full scan.
    // Only `Reset` on the parameter ends that assumption.
    let mut caller_filtered: std::collections::HashSet<String> = var_record_parameters(&masked);
    // Record variables that already called `SetAutoCalcFields` in this procedure.
    let mut auto_calc_records: std::collections::HashSet<String> = std::collections::HashSet::new();

    for (offset, line) in masked.lines().enumerate() {
        let line_num = start_line + offset as u32;
        let lower = line.trim().to_lowercase();
        if lower.is_empty() {
            continue;
        }

        let loop_head = is_loop_start(&lower);
        let is_repeat = lower == "repeat" || lower.starts_with("repeat ");
        let opens_block = lower == "begin"
            || lower.ends_with(" begin")
            || lower.ends_with("\tbegin")
            || lower.ends_with("do begin")
            || is_case_header(&lower);
        let closes_block = lower == "end"
            || lower.starts_with("end;")
            || lower.starts_with("end ")
            || lower.starts_with("end)");
        let closes_repeat = lower.starts_with("until ") || lower == "until";

        // A closing token first: `end else begin` both closes and opens.
        if closes_block {
            pop_block(&mut stack);
        }
        if closes_repeat {
            pop_block(&mut stack);
        }

        if loop_head {
            if is_repeat || opens_block {
                stack.push(Frame::Block { is_loop_body: true });
            } else {
                stack.push(Frame::PendingSingleStatementLoop);
            }
        } else if opens_block {
            // `for … do` on one line and `begin` on the next: the block *is*
            // the loop body.
            if matches!(stack.last(), Some(Frame::PendingSingleStatementLoop)) {
                stack.pop();
                stack.push(Frame::Block { is_loop_body: true });
            } else {
                stack.push(Frame::Block {
                    is_loop_body: false,
                });
            }
        }

        let in_loop = stack.iter().any(|frame| {
            matches!(
                frame,
                Frame::Block { is_loop_body: true } | Frame::PendingSingleStatementLoop
            )
        });

        for (receiver, method, method_end) in record_method_sites(&lower) {
            match method {
                "setrange" | "setfilter" => {
                    let (field, sets) = filter_call_effect(&lower, method_end);
                    let fields = filtered_records.entry(receiver.to_string()).or_default();
                    if sets {
                        fields.insert(field);
                    } else {
                        fields.remove(&field);
                    }
                }
                // `Reset` clears every filter on the record variable.
                "reset" => {
                    filtered_records.remove(receiver);
                    caller_filtered.remove(receiver);
                }
                "setautocalcfields" => {
                    auto_calc_records.insert(receiver.to_string());
                }
                _ => {}
            }
        }

        if in_loop {
            if contains_record_method(&lower, "findfirst")
                || contains_record_method(&lower, "findlast")
            {
                violations.push(make_violation(
                    SqlAntiPattern::FindInLoop,
                    "FindFirst/FindLast inside loop causes N+1 queries",
                    object_name,
                    proc_name,
                    file_path,
                    line_num,
                ));
            }
            if record_method_sites(&lower).any(|(_, method, end)| {
                method == "get" && lower[end..].trim_start().starts_with('(')
            }) {
                violations.push(make_violation(
                    SqlAntiPattern::GetInLoop,
                    "Get() inside loop causes N+1 queries",
                    object_name,
                    proc_name,
                    file_path,
                    line_num,
                ));
            }
            // The hint says to use SetAutoCalcFields, which this record
            // variable already did.
            if record_method_calls(&lower).any(|(receiver, name)| {
                name == "calcfields" && !auto_calc_records.contains(receiver)
            }) {
                violations.push(make_violation(
                    SqlAntiPattern::CalcFieldsInLoop,
                    "CalcFields() in loop is expensive — use SetAutoCalcFields() instead",
                    object_name,
                    proc_name,
                    file_path,
                    line_num,
                ));
            }
        }

        for (receiver, method) in record_method_calls(&lower) {
            if method != "findset" {
                continue;
            }
            let filtered = filtered_records
                .get(receiver)
                .is_some_and(|fields| !fields.is_empty());
            if !filtered && !caller_filtered.contains(receiver) {
                violations.push(make_violation(
                    SqlAntiPattern::FindSetWithoutFilters,
                    "FindSet() without filters causes full table scan",
                    object_name,
                    proc_name,
                    file_path,
                    line_num,
                ));
            }
        }

        // A statement consumed the pending single-statement loop body.
        let is_statement = !loop_head && !opens_block && !closes_block && !closes_repeat;
        if is_statement && matches!(stack.last(), Some(Frame::PendingSingleStatementLoop)) {
            stack.pop();
        }
    }
}

/// Lowercased names of the `var` Record parameters of the procedure whose full
/// text is `proc_text`.
///
/// Reads the text between the parentheses after the `procedure` or `trigger`
/// keyword, so attribute arguments before it are skipped. Parameters split on
/// `;` outside quotes. Only `var` parameters qualify: a `var` Record is the
/// caller's own record, filters included.
fn var_record_parameters(proc_text: &str) -> std::collections::HashSet<String> {
    let lower = proc_text.to_lowercase();
    let mut names = std::collections::HashSet::new();
    let Some(keyword) = ["procedure ", "trigger "]
        .iter()
        .filter_map(|keyword| lower.find(keyword))
        .min()
    else {
        return names;
    };
    let Some(open) = lower[keyword..].find('(').map(|index| index + keyword) else {
        return names;
    };
    let (mut depth, mut quoted, mut start, mut close) = (0i32, false, open + 1, None);
    let mut params: Vec<&str> = Vec::new();
    for (index, byte) in lower.bytes().enumerate().skip(open) {
        match byte {
            b'"' => quoted = !quoted,
            b'(' if !quoted => depth += 1,
            b')' if !quoted => {
                depth -= 1;
                if depth == 0 {
                    close = Some(index);
                    break;
                }
            }
            b';' if !quoted && depth == 1 => {
                params.push(&lower[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    if let Some(close) = close {
        params.push(&lower[start..close]);
    }
    for param in params {
        let Some(rest) = param.trim().strip_prefix("var ") else {
            continue;
        };
        let Some((name, type_text)) = rest.split_once(':') else {
            continue;
        };
        if type_text.trim_start().starts_with("record ") {
            names.insert(name.trim().to_string());
        }
    }
    names
}

/// Pop the innermost real block, discarding any unresolved single-statement
/// loop markers that sit above it.
fn pop_block(stack: &mut Vec<Frame>) {
    while matches!(stack.last(), Some(Frame::PendingSingleStatementLoop)) {
        stack.pop();
    }
    stack.pop();
}

/// Whether `lower` calls the record method `method` on some receiver, in either
/// the parenthesised (`Item.FindFirst()`) or the bare (`Item.FindFirst;`,
/// `if Item.FindFirst then`) form — both are legal AL.
fn contains_record_method(lower: &str, method: &str) -> bool {
    record_method_calls(lower).any(|(_, name)| name == method)
}

/// Iterate `(receiver, method)` pairs for every `<receiver>.<method>` in
/// `lower`, where `lower` is an already-lowercased, literal-stripped line.
fn record_method_calls(lower: &str) -> impl Iterator<Item = (&str, &str)> + '_ {
    record_method_sites(lower).map(|(receiver, method, _)| (receiver, method))
}

/// Like `record_method_calls`, and also yields the byte index just past the
/// method name, where the argument list starts.
fn record_method_sites(lower: &str) -> impl Iterator<Item = (&str, &str, usize)> + '_ {
    let bytes = lower.as_bytes();
    // The shared mask retains quoted receivers. Only dots outside their
    // quotes separate members. Doubled quotes toggle twice without a gap.
    let mut separators = lower.match_indices(['"', '.']);
    let mut quoted = false;
    std::iter::from_fn(move || {
        for (dot, separator) in separators.by_ref() {
            if separator == "\"" {
                quoted = !quoted;
                continue;
            }
            if quoted {
                continue;
            }
            // Masked comments can separate either side of the member dot.
            let method_start = lower.len() - lower[dot + 1..].trim_start().len();
            let mut method_end = method_start;
            while method_end < lower.len()
                && (bytes[method_end].is_ascii_alphanumeric() || bytes[method_end] == b'_')
            {
                method_end += 1;
            }
            if method_end == method_start {
                continue;
            }
            let receiver = receiver_before(lower, dot);
            if receiver.is_empty() {
                continue;
            }
            return Some((receiver, &lower[method_start..method_end], method_end));
        }
        None
    })
}

/// Reads the first argument of a `SetRange` or `SetFilter` call on one line.
/// Returns `(field, sets)`. A one-argument call clears the field, so `sets` is
/// false. A call with two or more arguments sets it, and so does a call whose
/// closing paren is on a later line.
///
/// `method_end` is the byte index just past the method name. The field key drops
/// surrounding double quotes, so `"No."` and `No.` name the same field. `lower`
/// is one lowercased line with its text literals blanked, so only double quotes
/// need tracking.
fn filter_call_effect(lower: &str, method_end: usize) -> (String, bool) {
    let rest = &lower[method_end..];
    let argument_list = rest.trim_start();
    if !argument_list.starts_with('(') {
        return (String::new(), true);
    }
    let open = lower.len() - argument_list.len();
    let bytes = lower.as_bytes();
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut first_separator = None;
    let mut commas = 0usize;
    let mut close = None;
    for (index, &byte) in bytes.iter().enumerate().skip(open + 1) {
        match byte {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            _ if in_single || in_double => {}
            b'(' => depth += 1,
            b')' if depth > 0 => depth -= 1,
            b')' => {
                close = Some(index);
                break;
            }
            b',' if depth == 0 => {
                commas += 1;
                first_separator.get_or_insert(index);
            }
            _ => {}
        }
    }
    let field_end = first_separator.or(close).unwrap_or(bytes.len());
    let field = lower[open + 1..field_end].trim();
    let field = field
        .strip_prefix('"')
        .and_then(|name| name.strip_suffix('"'))
        .unwrap_or(field);
    (field.to_string(), close.is_none() || commas > 0)
}

/// The identifier chain immediately preceding the `.` at `dot`.
fn receiver_before(lower: &str, dot: usize) -> &str {
    let before = lower[..dot].trim_end();
    if let Some(mut prefix) = before.strip_suffix('"') {
        // Inside an AL identifier, a doubled quote is part of the name.
        while let Some(open) = prefix.rfind('"') {
            let Some(rest) = prefix[..open].strip_suffix('"') else {
                return &before[open..];
            };
            prefix = rest;
        }
    }
    let start = before
        .char_indices()
        .rev()
        .find(|&(_, c)| !(c.is_alphanumeric() || c == '_' || c == '.' || c == '"'))
        .map_or(0, |(index, c)| index + c.len_utf8());
    before[start..].trim_end_matches('.')
}

/// Whether `lower` is a `case <expression> of` header. The case closes with its
/// own `end`, so the header opens a block the way `begin` does.
fn is_case_header(lower: &str) -> bool {
    lower.starts_with("case ") && lower.split_whitespace().last() == Some("of")
}

fn is_loop_start(lower: &str) -> bool {
    lower.starts_with("for ")
        || lower.starts_with("foreach ")
        || lower.starts_with("while ")
        || lower == "repeat"
        || lower.starts_with("repeat ")
}

fn make_violation(
    kind: SqlAntiPattern,
    message: &str,
    object: &str,
    procedure: &str,
    file: &str,
    line: u32,
) -> SqlPatternViolation {
    SqlPatternViolation {
        kind,
        message: message.to_string(),
        object: object.to_string(),
        procedure: procedure.to_string(),
        file: Some(file.to_string()),
        line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_workspace::Workspace;
    use std::path::PathBuf;

    fn workspace_with(files: Vec<(&str, &str)>) -> Workspace {
        let ws = Workspace::new();
        for (name, content) in files {
            ws.file_index
                .add_file(PathBuf::from(name), content.to_string());
        }
        ws
    }

    /// A file may declare several objects. A finding belongs to the object
    /// whose procedure raised it, not to the file's first object.
    #[test]
    fn a_finding_in_the_second_object_of_a_file_names_that_object() {
        let ws = workspace_with(vec![(
            "/src/Pair.al",
            r#"codeunit 50100 "First CU"
{
    procedure Clean()
    begin
    end;
}

codeunit 50101 "Second CU"
{
    procedure ProcessItems()
    var
        Item: Record Item;
        Line: Record "Sales Line";
    begin
        repeat
            if Item.FindFirst() then
                Message(Item."No.");
        until Line.Next() = 0;
    end;
}"#,
        )]);

        let violations = detect_sql_patterns(&ws).unwrap();
        let finding = violations
            .iter()
            .find(|v| v.kind == SqlAntiPattern::FindInLoop)
            .unwrap_or_else(|| panic!("expected a FindInLoop finding: {violations:?}"));
        assert_eq!(finding.object, "Second CU", "{violations:?}");
    }

    #[test]
    fn detects_findfirst_in_loop() {
        let ws = workspace_with(vec![(
            "/src/Bad.al",
            r#"codeunit 50100 "Bad CU"
{
    procedure ProcessItems()
    var
        Item: Record Item;
        Line: Record "Sales Line";
    begin
        repeat
            if Item.FindFirst() then
                Message(Item."No.");
        until Line.Next() = 0;
    end;
}"#,
        )]);

        let v = detect_sql_patterns(&ws).unwrap();
        assert!(
            v.iter().any(|x| x.kind == SqlAntiPattern::FindInLoop),
            "FindFirst in loop: {:?}",
            v
        );
    }

    #[test]
    fn detects_findset_without_filters() {
        let ws = workspace_with(vec![(
            "/src/Scan.al",
            r#"codeunit 50100 "Scanner"
{
    procedure ScanAll()
    var
        Customer: Record Customer;
    begin
        if Customer.FindSet() then
            repeat
                Message(Customer.Name);
            until Customer.Next() = 0;
    end;
}"#,
        )]);

        let v = detect_sql_patterns(&ws).unwrap();
        assert!(
            v.iter()
                .any(|x| x.kind == SqlAntiPattern::FindSetWithoutFilters),
            "FindSet no filter: {:?}",
            v
        );
    }

    #[test]
    fn filtered_findset_no_violation() {
        let ws = workspace_with(vec![(
            "/src/Good.al",
            r#"codeunit 50100 "Good CU"
{
    procedure ProcessActive()
    var
        Customer: Record Customer;
    begin
        Customer.SetRange(Blocked, false);
        if Customer.FindSet() then
            repeat
                Message(Customer.Name);
            until Customer.Next() = 0;
    end;
}"#,
        )]);

        let v = detect_sql_patterns(&ws).unwrap();
        let filt: Vec<_> = v
            .iter()
            .filter(|x| x.kind == SqlAntiPattern::FindSetWithoutFilters)
            .collect();
        assert!(filt.is_empty(), "Filtered FindSet no warn: {:?}", filt);
    }

    #[test]
    fn empty_workspace_no_violations() {
        assert!(detect_sql_patterns(&Workspace::new()).unwrap().is_empty());
    }

    #[test]
    fn detects_findfirst_after_nested_begin_end_in_loop() {
        let ws = workspace_with(vec![(
            "/src/Nested.al",
            r#"codeunit 50100 "Nested CU"
{
    procedure ProcessItems()
    var
        SalesLine: Record "Sales Line";
        Item: Record Item;
    begin
        for SalesLine.Next() = 1 to 10 do begin
            if SalesLine.Quantity > 0 then begin
                Message('Positive');
            end;
            if Item.FindFirst() then
                Message(Item."No.");
        end;
    end;
}"#,
        )]);

        let v = detect_sql_patterns(&ws).unwrap();
        assert!(
            v.iter().any(|x| x.kind == SqlAntiPattern::FindInLoop),
            "FindFirst after nested begin..end inside loop should be flagged: {:?}",
            v
        );
    }

    #[test]
    fn no_false_positive_for_findfirst_in_string_literal_or_comment() {
        let ws = workspace_with(vec![(
            "/src/Strings.al",
            r#"codeunit 50100 "Strings CU"
{
    procedure DoIt()
    var
        i: Integer;
        msg: Text;
    begin
        for i := 1 to 10 do begin
            msg := 'FindFirst() should not match';
            // .FindFirst() in a comment should not match either
            Message(msg);
        end;
    end;
}"#,
        )]);

        let v = detect_sql_patterns(&ws).unwrap();
        assert!(
            !v.iter().any(|x| x.kind == SqlAntiPattern::FindInLoop),
            "FindFirst inside string literal/comment must not be flagged. Got: {:?}",
            v
        );
    }

    /// The `end;` that closes a loop only decremented the begin counter, so
    /// everything after the loop stayed "in loop" until the next `end;`.
    #[test]
    fn statements_after_a_loop_are_not_reported_as_in_loop() {
        let ws = workspace_with(vec![(
            "/src/AfterLoop.al",
            r#"codeunit 50100 "After Loop"
{
    procedure Run()
    var
        i: Integer;
        Item: Record Item;
    begin
        for i := 1 to 10 do begin
            Message('x');
        end;
        if Item.FindFirst() then
            Message('after the loop');
    end;
}"#,
        )]);

        let v = detect_sql_patterns(&ws).unwrap();
        assert!(
            !v.iter().any(|x| x.kind == SqlAntiPattern::FindInLoop),
            "FindFirst after the loop must not be flagged: {:?}",
            v
        );
    }

    /// A single-statement loop body was pushed but never popped.
    #[test]
    fn single_statement_loop_is_tracked_and_then_popped() {
        let ws = workspace_with(vec![(
            "/src/SingleStatement.al",
            r#"codeunit 50100 "Single Statement"
{
    procedure Run()
    var
        i: Integer;
        Item: Record Item;
        Other: Record Item;
    begin
        for i := 1 to 10 do
            Item.CalcFields(Inventory);
        Other.CalcFields(Inventory);
    end;
}"#,
        )]);

        let v = detect_sql_patterns(&ws).unwrap();
        let calc: Vec<_> = v
            .iter()
            .filter(|x| x.kind == SqlAntiPattern::CalcFieldsInLoop)
            .collect();
        assert_eq!(
            calc.len(),
            1,
            "exactly the loop body must be flagged, not the statement after it: {:?}",
            v
        );
    }

    /// `Item.FindFirst;` / `if Item.FindFirst then` are legal AL and were missed.
    #[test]
    fn detects_bare_findfirst_without_parentheses() {
        let ws = workspace_with(vec![(
            "/src/Bare.al",
            r#"codeunit 50100 "Bare Find"
{
    procedure Run()
    var
        Item: Record Item;
        Line: Record "Sales Line";
    begin
        repeat
            if Item.FindFirst then
                Item.FindLast;
        until Line.Next() = 0;
    end;
}"#,
        )]);

        let v = detect_sql_patterns(&ws).unwrap();
        let finds: Vec<_> = v
            .iter()
            .filter(|x| x.kind == SqlAntiPattern::FindInLoop)
            .collect();
        assert_eq!(
            finds.len(),
            2,
            "both bare FindFirst and bare FindLast must be flagged: {:?}",
            v
        );
    }

    /// A filter on one record variable must not suppress the warning for another.
    #[test]
    fn findset_filter_tracking_is_per_record_variable() {
        let ws = workspace_with(vec![(
            "/src/PerVar.al",
            r#"codeunit 50100 "Per Var"
{
    procedure Run()
    var
        Customer: Record Customer;
        Vendor: Record Vendor;
    begin
        Customer.SetRange(Blocked, false);
        if Customer.FindSet() then
            Message('customers');
        if Vendor.FindSet() then
            Message('vendors');
    end;
}"#,
        )]);

        let v = detect_sql_patterns(&ws).unwrap();
        let unfiltered: Vec<_> = v
            .iter()
            .filter(|x| x.kind == SqlAntiPattern::FindSetWithoutFilters)
            .collect();
        assert_eq!(
            unfiltered.len(),
            1,
            "only the unfiltered Vendor.FindSet must be flagged: {:?}",
            v
        );
    }

    #[test]
    fn receiver_before_reads_the_identifier_chain() {
        assert_eq!(
            receiver_before("if customer.findset() then", 11),
            "customer"
        );
        // A quoted receiver keeps its quotes so two different quoted names stay
        // distinct in the per-variable filter set.
        assert_eq!(receiver_before("\"my rec\".setrange(", 8), "\"my rec\"");
        assert_eq!(receiver_before("salesline.findset()", 9), "salesline");
    }

    #[test]
    fn receiver_scan_handles_nbsp() {
        // NBSP and section sign are two bytes each. The scan must step over
        // the whole character, not `index + 1`, or the slice panics.
        for sep in ["\u{a0}", "\u{a7}"] {
            let text = format!("if{sep}cust.setrange(");
            assert_eq!(receiver_before(&text, text.find('.').unwrap()), "cust");
        }
    }

    #[test]
    fn filter_survives_second_findset() {
        let violations = violations_for(
            r#"    procedure Scan()
    begin
        Cust.SetRange("No.", '1000');
        Cust.FindSet();
        Cust.FindSet();
    end;"#,
        );
        assert!(!violations
            .iter()
            .any(|v| v.kind == SqlAntiPattern::FindSetWithoutFilters));
    }

    #[test]
    fn quoted_receiver_is_kept() {
        // Both quoted names used to blank to the same text, so the filter on
        // "Item Entry" also covered "Sales Line".
        let violations = violations_for(
            r#"    procedure Scan()
    begin
        "Item Entry".SetRange("Entry No.", 1);
        "Sales Line".FindSet();
    end;"#,
        );
        let unfiltered = violations
            .iter()
            .filter(|v| v.kind == SqlAntiPattern::FindSetWithoutFilters)
            .count();
        assert_eq!(unfiltered, 1);
    }

    #[test]
    fn case_block_keeps_depth() {
        let violations = violations_for(
            r#"    procedure Scan()
    begin
        for i := 1 to 2 do begin
            case i of
                1:
                    Cust.Init();
            end;
            Cust.FindFirst();
        end;
    end;"#,
        );
        let in_loop = violations
            .iter()
            .filter(|v| v.kind == SqlAntiPattern::FindInLoop)
            .count();
        assert_eq!(in_loop, 1);
    }

    #[test]
    fn commented_call_is_ignored() {
        let violations = violations_for(
            r#"    procedure Scan()
    begin
        Cust.Init(); // Cust.FindSet();
    end;"#,
        );
        assert!(!violations
            .iter()
            .any(|v| v.kind == SqlAntiPattern::FindSetWithoutFilters));
    }

    #[test]
    fn comments_and_literals_cannot_set_or_clear_filters() {
        let violations = violations_for(
            r#"    procedure Scan()
    begin
        "A//B".SetRange("No.", '1000');
        Message('don''t /* Other.FindSet(); // */'); // Other.FindSet();
        /* "A//B".Reset();
           Other.SetRange("No.", '1000');
           Ghost.FindSet();
        é */ Other.FindSet();
        "A//B".FindSet();
    end;"#,
        );
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert_eq!(violations[0].kind, SqlAntiPattern::FindSetWithoutFilters);
        assert_eq!(violations[0].line, 10);
    }

    #[test]
    fn block_comment_does_not_consume_a_single_statement_loop() {
        let violations = violations_for(
            r#"    procedure Scan()
    begin
        for i := 1 to 2 do
            /* Ghost.Get(1);
               Ghost.FindFirst();
            */ "Sales Line".FindFirst();
        Other.FindFirst();
    end;"#,
        );
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert_eq!(violations[0].kind, SqlAntiPattern::FindInLoop);
        assert_eq!(violations[0].line, 8);
    }

    #[test]
    fn dots_inside_quoted_names_are_not_method_calls() {
        let violations = violations_for(
            r#"    procedure Scan()
    begin
        for i := 1 to 2 do begin
            Message("Ghost.FindSet()", "Ghost.Get(1)");
            "Customer's /* Copy */".Get(i);
        end;
    end;"#,
        );
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert_eq!(violations[0].kind, SqlAntiPattern::GetInLoop);
        assert_eq!(violations[0].line, 7);
    }

    #[test]
    fn escaped_quotes_keep_receivers_distinct() {
        let violations = violations_for(
            r#"    procedure Scan()
    begin
        "A""X".SetRange("No.", '1');
        "A""X".FindSet();
        "B""X".FindSet();
    end;"#,
        );
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert_eq!(violations[0].kind, SqlAntiPattern::FindSetWithoutFilters);
        assert_eq!(violations[0].line, 7);
    }

    #[test]
    fn get_accepts_a_comment_before_its_arguments() {
        let violations = violations_for(
            r#"    procedure Scan()
    begin
        for i := 1 to 2 do begin
            Cust.GetValue(i);
            Cust.Get/* key */(i);
        end;
        Cust.Get(i);
    end;"#,
        );
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert_eq!(violations[0].kind, SqlAntiPattern::GetInLoop);
        assert_eq!(violations[0].line, 7);
    }

    #[test]
    fn parameter_comment_preserves_caller_filters_only_for_var_records() {
        let violations = violations_for(
            r#"    procedure Scan(/* caller filtered */ var Cust: Record Customer; Other: Record Customer)
    begin
        Cust.FindSet();
        Other.FindSet();
    end;"#,
        );
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert_eq!(violations[0].kind, SqlAntiPattern::FindSetWithoutFilters);
        assert_eq!(violations[0].line, 6);
    }

    #[test]
    fn get_accepts_comments_on_either_side_of_the_member_dot() {
        let violations = violations_for(
            r#"    procedure Scan()
    begin
        for i := 1 to 2 do begin
            Cust./* key */Get(i);
            Cust/* key */.Get(i);
            Cust./* key */GetValue(i);
        end;
        Cust/* key */.Get(i);
    end;"#,
        );
        assert_eq!(violations.len(), 2, "{violations:?}");
        for (violation, line) in violations.iter().zip([6, 7]) {
            assert_eq!(violation.kind, SqlAntiPattern::GetInLoop);
            assert_eq!(violation.line, line);
        }
    }

    fn violations_for(body: &str) -> Vec<SqlPatternViolation> {
        let source = format!("codeunit 50100 \"T\"\n{{\n{body}\n}}");
        detect_sql_patterns(&workspace_with(vec![("/src/T.al", source.as_str())])).unwrap()
    }

    #[test]
    fn findset_on_a_var_record_parameter_is_not_reported() {
        let violations = violations_for(
            r#"    procedure Build(var Entry: Record "Item Ledger Entry"; Copy: Record Item; Count: Integer)
    begin
        if Entry.FindSet() then
            repeat
            until Entry.Next() = 0;
        if Copy.FindSet() then;
    end;"#,
        );
        let sets: Vec<_> = violations
            .iter()
            .filter(|v| v.kind == SqlAntiPattern::FindSetWithoutFilters)
            .collect();
        assert_eq!(
            sets.len(),
            1,
            "only the by-value Copy is reported: {violations:?}"
        );
    }

    #[test]
    fn reset_of_a_var_record_parameter_makes_findset_reportable_again() {
        let violations = violations_for(
            r#"    procedure Build(var Entry: Record Item)
    begin
        Entry.Reset();
        if Entry.FindSet() then;
    end;"#,
        );
        assert!(violations
            .iter()
            .any(|v| v.kind == SqlAntiPattern::FindSetWithoutFilters));
    }

    #[test]
    fn earlier_set_auto_calc_fields_silences_the_calc_fields_hint() {
        let violations = violations_for(
            r#"    procedure Run()
    var
        Line: Record "Sales Line";
        Other: Record "Sales Line";
    begin
        Line.SetAutoCalcFields("Reserved Quantity");
        Line.SetRange(Type, Line.Type::Item);
        Other.SetRange(Type, Other.Type::Item);
        if Line.FindSet() then
            repeat
                Line.CalcFields("Reserved Quantity");
            until Line.Next() = 0;
        if Other.FindSet() then
            repeat
                Other.CalcFields("Reserved Quantity");
            until Other.Next() = 0;
    end;"#,
        );
        let calc: Vec<_> = violations
            .iter()
            .filter(|v| v.kind == SqlAntiPattern::CalcFieldsInLoop)
            .collect();
        assert_eq!(calc.len(), 1, "only Other is reported: {violations:?}");
    }

    #[test]
    fn inactive_setrange_does_not_count() {
        let source = r#"codeunit 50100 "T"
{
    procedure Run()
    var
        Customer: Record Customer;
    begin
#if NOTDEFINED
        Customer.SetRange("No.", 'X');
#endif
        if Customer.FindSet() then;
    end;
}
"#;
        let without_symbols =
            detect_sql_patterns(&workspace_with(vec![("/src/T.al", source)])).unwrap();
        assert!(
            without_symbols
                .iter()
                .any(|v| v.kind == SqlAntiPattern::FindSetWithoutFilters),
            "NOTDEFINED is off, so the SetRange is not run: {without_symbols:?}"
        );

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.json"),
            r#"{"id":"00000000-0000-0000-0000-000000000001","name":"a","preprocessorSymbols":["NOTDEFINED"]}"#,
        )
        .unwrap();
        let file = dir.path().join("T.Codeunit.al");
        let with_symbol =
            detect_sql_patterns(&workspace_with(vec![(file.to_str().unwrap(), source)])).unwrap();
        assert!(
            !with_symbol
                .iter()
                .any(|v| v.kind == SqlAntiPattern::FindSetWithoutFilters),
            "NOTDEFINED is defined, so the SetRange filters the record: {with_symbol:?}"
        );
    }

    #[test]
    fn clearing_the_last_filter_reports_findset() {
        let violations = violations_for(
            r#"    procedure Run()
    var
        Customer: Record Customer;
    begin
        Customer.SetRange("No.", 'X');
        Customer.SetRange("No.");
        if Customer.FindSet() then;
    end;"#,
        );
        assert!(
            violations
                .iter()
                .any(|v| v.kind == SqlAntiPattern::FindSetWithoutFilters),
            "clearing the only filter leaves the FindSet unfiltered: {violations:?}"
        );
    }

    #[test]
    fn clearing_one_of_two_filters_keeps_the_record_filtered() {
        let violations = violations_for(
            r#"    procedure Run()
    var
        Customer: Record Customer;
    begin
        Customer.SetRange("No.", 'X');
        Customer.SetRange(Name, 'Y');
        Customer.SetRange("No.");
        if Customer.FindSet() then;
    end;"#,
        );
        assert!(
            !violations
                .iter()
                .any(|v| v.kind == SqlAntiPattern::FindSetWithoutFilters),
            "Name is still filtered: {violations:?}"
        );
    }
}
