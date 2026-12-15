//! Whether an identifier sits in a call position, for the reference lens.

/// Whether `node` is the name of a call, with an argument list or as a
/// whole statement such as `MyProc;` or `CurrPage.Update;`. In a larger
/// expression `Rec.Amount` is read as a field.
pub(super) fn is_call_site(node: tree_sitter::Node<'_>) -> bool {
    if al_syntax::is_call_reference(node) {
        return true;
    }
    if !matches!(node.kind(), "identifier" | "quoted_identifier") {
        return false;
    }
    let callee = match node.parent() {
        Some(parent) if parent.kind() == "name" => parent,
        _ => node,
    };
    let Some(outer) = callee.parent() else {
        return false;
    };
    let Some(postfix) = outer.parent() else {
        return false;
    };
    match outer.kind() {
        "primary_expression" => {
            postfix.kind() == "postfix_expression" && is_bare_statement_expression(postfix)
        }
        "member_suffix" => {
            outer.child_by_field_name("member") == Some(callee)
                && postfix.child(postfix.child_count().saturating_sub(1)) == Some(outer)
                && is_bare_statement_expression(postfix)
        }
        _ => false,
    }
}

/// True when `postfix` is the whole of an expression statement.
///
/// `MyProc;` parses as
/// `statement > expression_statement > expression > unary_expression >
/// postfix_expression`, with the `expression` holding that one child. An
/// assignment target (`V := 5;`) sits in the same shape but under an
/// `expression` with three children, so the single-child test keeps it out.
fn is_bare_statement_expression(postfix: tree_sitter::Node<'_>) -> bool {
    let Some(unary) = postfix.parent() else {
        return false;
    };
    if unary.kind() != "unary_expression" {
        return false;
    }
    let Some(expression) = unary.parent() else {
        return false;
    };
    if expression.kind() != "expression" || expression.named_child_count() != 1 {
        return false;
    }
    expression
        .parent()
        .is_some_and(|parent| parent.kind() == "expression_statement")
}

#[cfg(test)]
mod tests {
    use super::is_call_site;
    use al_syntax::parser::AlParser;

    /// Whether each `identifier` named `name` in `body` is a call site, in
    /// source order. `body` is placed inside a procedure of a codeunit.
    fn call_sites_named(body: &str, name: &str) -> Vec<bool> {
        let source = format!(
            "codeunit 50100 Probe\n{{\n    procedure Run()\n    begin\n{body}\n    end;\n}}\n"
        );
        let parsed = AlParser::new().parse(&source);
        assert!(parsed.errors.is_empty(), "{source}: {:?}", parsed.errors);
        let mut found = Vec::new();
        al_syntax::walk_tree(parsed.tree.root_node(), &mut |node| {
            if matches!(node.kind(), "identifier" | "quoted_identifier")
                && node.utf8_text(source.as_bytes()) == Ok(name)
            {
                found.push(is_call_site(node));
            }
        });
        assert!(!found.is_empty(), "no identifier {name} in {source}");
        found
    }

    #[test]
    fn a_call_with_parentheses_is_a_call_site() {
        assert_eq!(call_sites_named("        Foo();", "Foo"), [true]);
        assert_eq!(call_sites_named("        V := Foo(1);", "Foo"), [true]);
    }

    #[test]
    fn a_parameterless_call_without_parentheses_is_a_call_site() {
        assert_eq!(call_sites_named("        Foo;", "Foo"), [true]);
    }

    #[test]
    fn a_member_call_counts_the_member() {
        assert_eq!(call_sites_named("        Rec.Foo();", "Foo"), [true]);
        assert_eq!(call_sites_named("        V := Rec.Foo(1);", "Foo"), [true]);
    }

    #[test]
    fn a_parenthesis_less_member_call_counts_only_in_statement_position() {
        assert_eq!(
            call_sites_named("        CurrPage.Update;", "Update"),
            [true]
        );
        assert_eq!(
            call_sites_named("        V := Rec.Amount;", "Amount"),
            [false]
        );
    }

    #[test]
    fn an_assignment_target_and_a_plain_read_are_not_call_sites() {
        assert_eq!(call_sites_named("        V := 5;", "V"), [false]);
        assert_eq!(call_sites_named("        V := V + 1;", "V"), [false, false]);
    }
}
