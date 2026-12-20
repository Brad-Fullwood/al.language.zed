//! Whether an identifier sits in a call position, for the reference lens.

use tree_sitter::Node;

/// Only the final name of an expression could be an implicit call to a
/// parameterless procedure. Its binding separates it from a variable or field.
pub(super) fn is_value<'tree>(node: Node<'tree>, ancestors: &[Node<'tree>]) -> bool {
    if !matches!(node.kind(), "identifier" | "quoted_identifier") {
        return false;
    }
    let [.., postfix, outer, name] = ancestors else {
        return false;
    };
    name.kind() == "name"
        && matches!(
            outer.kind(),
            "primary_expression" | "member_suffix" | "scope_suffix"
        )
        && postfix.kind() == "postfix_expression"
        && node.end_byte() == postfix.end_byte()
}

/// Whether `node` is the name of a call, with an argument list or as a
/// whole statement such as `MyProc;` or `CurrPage.Update;`. In a larger
/// expression `Rec.Amount` is read as a field.
pub(super) fn is_call_site<'tree>(node: Node<'tree>, ancestors: &[Node<'tree>]) -> bool {
    if al_syntax::navigation::is_call_reference_with_parents(node, ancestors.iter().rev().copied())
    {
        return true;
    }
    if !matches!(node.kind(), "identifier" | "quoted_identifier") {
        return false;
    }
    let (callee, parents) = match ancestors.split_last() {
        Some((&name, above)) if name.kind() == "name" => (name, above),
        _ => (node, ancestors),
    };
    // `MyProc;` is the whole expression statement. An assignment target
    // (`V := 5;`) has the same ancestors but the expression has three children.
    let [.., statement, expression, unary, postfix, outer] = parents else {
        return false;
    };
    if unary.kind() != "unary_expression"
        || expression.kind() != "expression"
        || expression.named_child_count() != 1
        || statement.kind() != "expression_statement"
    {
        return false;
    }
    match outer.kind() {
        "primary_expression" => postfix.kind() == "postfix_expression",
        "member_suffix" => {
            outer.child_by_field_name("member") == Some(callee)
                && postfix.child(postfix.child_count().saturating_sub(1)) == Some(*outer)
        }
        _ => false,
    }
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
        al_syntax::traversal::walk_with_ancestors(parsed.tree.root_node(), |node, ancestors| {
            if matches!(node.kind(), "identifier" | "quoted_identifier")
                && node.utf8_text(source.as_bytes()) == Ok(name)
            {
                found.push(is_call_site(node, ancestors));
            }
            true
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
