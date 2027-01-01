//! Parsing and formatting the AL type and signature text that hover,
//! completion and signature help display.

use super::ResolvedType;
pub(super) use al_syntax::type_resolver::collection_arguments;
use al_syntax::IdentifierText;

/// Keep namespace separators distinct from dots in a single AL identifier.
/// The same text is used by hover, completion and overload matching.
pub(crate) fn variable_type_detail(variable: &al_syntax::VariableDecl) -> String {
    if let (true, Some(qualified)) = (variable.subtype_is_qualified, &variable.type_subtype) {
        return format!("{} {qualified}", variable.type_name);
    }
    unqualified_type_detail(&variable.type_name, variable.type_subtype.as_deref())
}

pub(crate) fn format_type_detail(type_name: &str, subtype: Option<&str>) -> String {
    // Dotted object types from parse_type_expr retain their source spelling.
    // A declaration such as Enum Sales."Stage" must round trip without the
    // whole path turning into a single identifier. VariableDecl, by contrast,
    // has a separate qualification flag and stores decoded literal names.
    if let Some(subtype) = subtype.filter(|s| s.contains('.') && s.ends_with('"')) {
        return format!("{type_name} {subtype}");
    }
    unqualified_type_detail(type_name, subtype)
}

fn unqualified_type_detail(type_name: &str, subtype: Option<&str>) -> String {
    match subtype {
        Some(subtype) if subtype.contains('"') => format!(
            "{type_name} \"{}\"",
            al_project::scaffold::al_escape_name(subtype)
        ),
        Some(subtype) if !subtype.is_empty() => format!("{type_name} \"{subtype}\""),
        _ => type_name.to_string(),
    }
}

pub(crate) fn split_last<'a>(value: &'a str, needle: &str) -> Option<(&'a str, &'a str)> {
    // Split on the last occurrence of `needle` that is NOT inside a quoted
    // identifier, so a `.`/`::` within `"a.b"` is not mistaken for a member
    // separator (which would leave `"a` / `b"` and fail to resolve the
    // receiver). Scanning by char index keeps every slice on a char boundary,
    // so multi-byte content inside quotes can't panic.
    // Nor inside an argument list: in `Token.AsValue(A.B).AsText` the last
    // separator is the one before `AsText`.
    let mut in_quotes = false;
    let mut depth = 0usize;
    let mut last: Option<usize> = None;
    for (i, c) in value.char_indices() {
        match c {
            '"' => in_quotes = !in_quotes,
            _ if in_quotes => {}
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 && value[i..].starts_with(needle) => last = Some(i),
            _ => {}
        }
    }
    let idx = last?;
    Some((&value[..idx], &value[idx + needle.len()..]))
}

/// Preserve the last namespace separator through lookup, which also
/// accepts decoded literal names from the workspace index.
pub(crate) fn source_object_name(raw: &str) -> String {
    match split_last(raw, ".") {
        Some((ns, name)) => format!(
            r#"{}."{}""#,
            ns.trim(),
            al_project::scaffold::al_escape_name(&name.trim().unquote_identifier())
        ),
        None => raw.to_owned(),
    }
}

pub(crate) fn parse_type_expr(value: &str) -> ResolvedType {
    let trimmed = value.trim();
    // `array[10] of Text` names an array of `Text`; splitting on the first
    // space instead produced `array[10]` with subtype `of Text`, which no
    // builtin lookup matches.
    if let Some((_, element)) = split_array_element(trimmed) {
        return parse_type_expr(element);
    }
    // An inline Option has a list of values, not an object name. In
    // particular, stripping a single pair of quotes would merge members.
    if al_syntax::type_resolver::option_keyword(trimmed).is_some()
        || collection_arguments(trimmed).is_some()
    {
        return ResolvedType {
            type_name: trimmed.to_string(),
            type_subtype: None,
        };
    }
    if let Some((name, subtype)) = trimmed.split_once(' ') {
        let subtype = subtype.trim().trim_matches('\'');
        // Decode an individual quoted identifier once. A qualified name
        // must keep the quotes around its final component until lookup.
        let clean_subtype = if subtype.contains('.')
            && (name.is_identifier("Record")
                || name.is_identifier("Codeunit")
                || name.is_identifier("Enum"))
        {
            std::borrow::Cow::Owned(source_object_name(subtype))
        } else if subtype.contains('.') && split_last(subtype, ".").is_some() {
            std::borrow::Cow::Borrowed(subtype)
        } else {
            subtype.unquote_identifier()
        };
        if !clean_subtype.is_empty() {
            return ResolvedType {
                type_name: name.trim().to_string(),
                type_subtype: Some(clean_subtype.into_owned()),
            };
        }
    }
    ResolvedType {
        type_name: trimmed.unquote_identifier().into_owned(),
        type_subtype: None,
    }
}

/// `array[10] of Text` split into its dimensions and its element type.
pub(crate) fn split_array_element(value: &str) -> Option<(&str, &str)> {
    let (keyword, rest) = value.split_at_checked(5)?;
    if !keyword.eq_ignore_ascii_case("array") || !rest.trim_start().starts_with('[') {
        return None;
    }
    let close = value.find(']')?;
    let (of, element) = value.get(close + 1..)?.trim_start().split_at_checked(2)?;
    if !of.eq_ignore_ascii_case("of")
        || !element.starts_with(char::is_whitespace)
        || element.trim().is_empty()
    {
        return None;
    }
    Some((&value[..close + 1], element.trim()))
}

/// `Text[100]` -> `Text`, matching `al_syntax::parse_type_reference`.
///
/// A length-qualified type kept its `[100]`, so `builtin_for` looked up
/// `Text[100]Class`, missed, and `Rec.Description.` offered no Text methods at
/// all while the same variable declared locally worked.
pub(crate) fn strip_length(name: &str) -> &str {
    match name.split_once('[') {
        Some((base, rest)) if rest.ends_with(']') && !base.is_empty() => base,
        _ => name,
    }
}

pub(super) fn format_method_signature(
    name: &str,
    parameters: &[al_symbols::ParameterSymbol],
    return_type: Option<&str>,
) -> String {
    let params = parameters
        .iter()
        .map(|param| {
            let prefix = if param.is_var { "var " } else { "" };
            format!("{prefix}{}: {}", param.name, param.type_name)
        })
        .collect::<Vec<_>>()
        .join("; ");
    match return_type {
        Some(ret) => format!("{name}({params}): {ret}"),
        None => format!("{name}({params})"),
    }
}

pub(crate) fn format_builtin_signature(method: &al_semantic::BuiltinMethod) -> String {
    let params = method
        .parameters
        .iter()
        .map(|param| {
            let prefix = if param.is_var { "var " } else { "" };
            format!("{prefix}{}: {}", param.name, param.type_name)
        })
        .collect::<Vec<_>>()
        .join("; ");
    match method.return_type.as_deref() {
        Some("None" | "Void" | "") => format!("{}({params})", method.name),
        Some(ret) => format!("{}({params}): {ret}", method.name),
        None => format!("{}({params})", method.name),
    }
}

/// The return type in a procedure detail string such as
/// `"(var Header: Record; Preview: Boolean): Boolean"`, or `None` when the
/// procedure returns nothing.
///
/// Splitting on the last `": "` anywhere found the separator inside the
/// *parameter list* of a void procedure: `(var Cust: Record Customer)` yielded
/// `Record Customer)`, which made `Helper.GetCustomer.` offer the whole
/// TableClass method list and put a trailing `)` on every field lookup. The
/// return type is what follows the `": "` after the parameter list's closing
/// paren.
pub(crate) fn extract_return_type(detail: &str) -> Option<&str> {
    let after = al_syntax::context::scan_signature(detail, |_, _, _| {})?;
    let ret = after.trim_start().strip_prefix(':')?.trim();
    (!ret.is_empty()).then_some(ret)
}

pub(crate) fn extract_doc_comment(text: &str, line_idx: usize) -> Option<String> {
    doc_comment_at(&al_syntax::SourceLines::new(text.as_bytes()), line_idx)
}

pub(super) fn doc_comment_at(
    lines: &al_syntax::SourceLines<'_>,
    line_idx: usize,
) -> Option<String> {
    let mut docs = Vec::new();
    let mut idx = line_idx;
    while idx > 0 {
        idx -= 1;
        let line = lines.line(idx).trim_start();
        if !line.starts_with("///") {
            break;
        }
        docs.push(line.trim_start_matches("///").trim().to_string());
    }

    if docs.is_empty() {
        None
    } else {
        docs.reverse();
        Some(docs.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_type_expr_splits_name_and_quoted_subtype() {
        let ty = parse_type_expr("Record \"Sales Header\"");
        assert_eq!(ty.type_name, "Record");
        assert_eq!(ty.type_subtype.as_deref(), Some("Sales Header"));
    }

    #[test]
    fn qualified_package_name_and_embedded_quote_survive_type_parsing() {
        for (input, expected) in [
            (r#"Record "Order ""Line""""#, r#"Order "Line""#),
            (
                r#"Record Sales.Core."Order ""Line""""#,
                r#"Sales.Core."Order ""Line""""#,
            ),
        ] {
            assert_eq!(
                parse_type_expr(input).type_subtype.as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn enum_qualification_survives_the_round_trip_through_a_resolved_type() {
        for (declaration, display) in [
            ("Enum Warehouse.StageKind", r#"Enum Warehouse."StageKind""#),
            (
                r#"Enum "Warehouse.StageKind""#,
                r#"Enum "Warehouse.StageKind""#,
            ),
            (r#"Enum "First. ""Step""""#, r#"Enum "First. ""Step""""#),
            (
                r#"Enum Sales.Core."My ""Name""""#,
                r#"Enum Sales.Core."My ""Name""""#,
            ),
            (r#"Enum "My ""Name""""#, r#"Enum "My ""Name""""#),
        ] {
            let ty = parse_type_expr(declaration);
            assert_eq!(
                format_type_detail(&ty.type_name, ty.type_subtype.as_deref()),
                display,
                "{declaration}"
            );
        }
    }

    #[test]
    fn parse_type_expr_strips_single_quoted_subtype() {
        let ty = parse_type_expr("Codeunit 'My Cu'");
        assert_eq!(ty.type_name, "Codeunit");
        assert_eq!(ty.type_subtype.as_deref(), Some("My Cu"));
    }

    #[test]
    fn parse_type_expr_simple_type_has_no_subtype() {
        let ty = parse_type_expr("  Integer  ");
        assert_eq!(ty.type_name, "Integer");
        assert_eq!(ty.type_subtype, None);
    }

    #[test]
    fn parse_type_expr_unquoted_subtype_collapses_to_name_only() {
        // When the post-space segment is non-empty but is e.g. just whitespace
        // after trimming quotes, the function falls through to the no-subtype
        // branch. Here a trailing space-only subtype yields name-only.
        let ty = parse_type_expr("Text ");
        assert_eq!(ty.type_name, "Text");
        assert_eq!(ty.type_subtype, None);
    }

    #[test]
    fn parse_type_expr_strips_outer_quotes_from_single_token() {
        // A single quoted token with no inner space stays name-only with the
        // quotes stripped (the space-split branch is not taken).
        let ty = parse_type_expr("\"QuotedOnly\"");
        assert_eq!(ty.type_name, "QuotedOnly");
        assert_eq!(ty.type_subtype, None);
    }

    #[test]
    fn parse_type_expr_splits_on_first_space() {
        // split_once(' ') splits on the FIRST space, so a leading quote becomes
        // part of the name and the remainder (minus quotes) becomes the subtype.
        let ty = parse_type_expr("\"Quoted Only\"");
        assert_eq!(ty.type_name, "\"Quoted");
        assert_eq!(ty.type_subtype.as_deref(), Some("Only"));
    }

    #[test]
    fn extract_return_type_finds_trailing_type() {
        assert_eq!(
            extract_return_type("(a: Integer): Boolean"),
            Some("Boolean")
        );
    }

    #[test]
    fn extract_return_type_allows_parentheses_inside_identifiers() {
        assert_eq!(
            extract_return_type(r#"(x: Record "Closing )"): Record "Amount (LCY)""#),
            Some(r#"Record "Amount (LCY)""#),
        );
        assert_eq!(
            extract_return_type("(Name: Text /* ); */): Date"),
            Some("Date")
        );
        assert_eq!(
            extract_return_type("(A: Boolean; // ))\n T: Text): Date"),
            Some("Date")
        );
    }

    #[test]
    fn extract_return_type_takes_last_colon_segment() {
        assert_eq!(extract_return_type("(x: Code[20]): Text"), Some("Text"));
    }

    /// `Text[100]` and `array[10] of Text` are the spellings a table field
    /// uses. Both used to survive into `type_name`, so `builtin_for` looked up
    /// `Text[100]Class`, missed, and the member list came back empty.
    #[test]
    fn parse_type_expr_handles_a_length_and_an_array() {
        let text = parse_type_expr("Text[100]");
        assert_eq!(text.type_name, "Text[100]");
        assert_eq!(strip_length(&text.type_name), "Text");
        assert_eq!(text.type_subtype, None);

        let code = parse_type_expr("Code[20]");
        assert_eq!(strip_length(&code.type_name), "Code");

        let array = parse_type_expr("array[10] of Text");
        assert_eq!(array.type_name, "Text");
        assert_eq!(array.type_subtype, None);

        let records = parse_type_expr("array[5] of Record \"Sales Header\"");
        assert_eq!(records.type_name, "Record");
        assert_eq!(records.type_subtype.as_deref(), Some("Sales Header"));
    }

    /// A void procedure has no return type. Finding the `": "` inside its
    /// parameter list reported one, and `Helper.GetCustomer.` then offered the
    /// whole TableClass method list.
    #[test]
    fn extract_return_type_is_none_for_a_void_procedure() {
        assert_eq!(extract_return_type("(a: Integer)"), None);
        assert_eq!(extract_return_type("(var Cust: Record Customer)"), None);
        assert_eq!(extract_return_type("()"), None);
    }

    #[test]
    fn extract_return_type_none_without_separator() {
        assert_eq!(extract_return_type("(Integer)"), None);
    }

    #[test]
    fn split_last_splits_on_last_occurrence() {
        assert_eq!(split_last("a::b::c", "::"), Some(("a::b", "c")));
        assert_eq!(split_last("a.b.c", "."), Some(("a.b", "c")));
        assert_eq!(
            split_last("Token.AsValue(A.B).AsText", "."),
            Some(("Token.AsValue(A.B)", "AsText"))
        );
    }

    #[test]
    fn split_last_none_when_missing() {
        assert_eq!(split_last("abc", "::"), None);
    }

    #[test]
    fn split_last_ignores_separators_inside_quotes() {
        // A `.` inside a quoted identifier is not a member separator.
        assert_eq!(split_last("\"a.b\"", "."), None);
        // Member access on a quoted receiver splits at the outer dot only.
        assert_eq!(
            split_last("\"a.b\".DoWork", "."),
            Some(("\"a.b\"", "DoWork"))
        );
        // A quoted member with dots keeps the receiver intact.
        assert_eq!(
            split_last("Rec.\"Field.Name\"", "."),
            Some(("Rec", "\"Field.Name\""))
        );
        // `::` inside quotes is likewise ignored.
        assert_eq!(split_last("\"a::b\"", "::"), None);
    }

    #[test]
    fn format_method_signature_with_params_and_return() {
        let params = vec![
            al_symbols::ParameterSymbol {
                name: "Amount".into(),
                type_name: "Decimal".into(),
                is_var: false,
            },
            al_symbols::ParameterSymbol {
                name: "Result".into(),
                type_name: "Integer".into(),
                is_var: true,
            },
        ];
        let sig = format_method_signature("Calc", &params, Some("Boolean"));
        assert_eq!(sig, "Calc(Amount: Decimal; var Result: Integer): Boolean");
    }

    #[test]
    fn format_method_signature_no_return_no_params() {
        let sig = format_method_signature("Run", &[], None);
        assert_eq!(sig, "Run()");
    }

    #[test]
    fn format_builtin_signature_renders_var_prefix_and_return() {
        let method = al_semantic::BuiltinMethod {
            is_static: false,
            on_prem_only: false,
            deprecated_since: None,
            name: "Get".into(),
            parameters: vec![
                al_semantic::MethodParameter {
                    name: "Key".into(),
                    type_name: "Code[20]".into(),
                    is_var: false,
                    ..Default::default()
                },
                al_semantic::MethodParameter {
                    name: "Rec".into(),
                    type_name: "Record".into(),
                    is_var: true,
                    ..Default::default()
                },
            ],
            return_type: Some("Boolean".into()),
            documentation: String::new(),
        };
        let sig = format_builtin_signature(&method);
        assert_eq!(sig, "Get(Key: Code[20]; var Rec: Record): Boolean");
    }

    #[test]
    fn format_builtin_signature_no_return() {
        let method = al_semantic::BuiltinMethod {
            is_static: false,
            on_prem_only: false,
            deprecated_since: None,
            name: "Init".into(),
            parameters: Vec::new(),
            return_type: None,
            documentation: String::new(),
        };
        assert_eq!(format_builtin_signature(&method), "Init()");
    }

    #[test]
    fn format_type_detail_with_subtype_quotes_it() {
        assert_eq!(
            format_type_detail("Record", Some("Customer")),
            "Record \"Customer\""
        );
    }

    #[test]
    fn format_type_detail_empty_subtype_is_name_only() {
        assert_eq!(format_type_detail("Integer", Some("")), "Integer");
        assert_eq!(format_type_detail("Integer", None), "Integer");
    }

    #[test]
    fn extract_doc_comment_collects_preceding_triple_slash_lines() {
        let text = "/// First line.\n/// Second line.\nprocedure Foo()";
        let doc = extract_doc_comment(text, 2).expect("doc comment found");
        assert_eq!(doc, "First line.\nSecond line.");
    }

    #[test]
    fn extract_doc_comment_stops_at_non_doc_line() {
        let text = "// regular comment\n/// real doc\nprocedure Foo()";
        let doc = extract_doc_comment(text, 2).expect("doc found");
        assert_eq!(doc, "real doc");
    }

    #[test]
    fn extract_doc_comment_none_when_no_docs() {
        let text = "procedure Foo()\nbegin\nend;";
        assert_eq!(extract_doc_comment(text, 1), None);
    }

    #[test]
    fn extract_doc_comment_boundary_line_zero_and_past_end() {
        let text = "/// doc\nprocedure Foo()";
        assert_eq!(extract_doc_comment(text, 0), None);
        assert_eq!(extract_doc_comment(text, 99), None);
    }
}
