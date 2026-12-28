//! Resolve explicit calls before local renaming can hide a shadow. ObjectNames
//! covers implicit calls and does not retain overloads or procedure bodies.
use super::bytecode::Program;
use al_syntax::{binding, traversal::walk_with_ancestors, IdentifierText};
use std::{collections::HashMap, rc::Rc};
use tree_sitter::Node;

pub(super) struct Links {
    calls: HashMap<String, usize>,
    allow_abs: bool,
}

// The syntax tree represents Boolean literals as names. Classify the raw
// spelling before unquoting so renaming and numeric binding agree.
pub(super) fn reference_key(raw: &str) -> Option<String> {
    if raw.eq_ignore_ascii_case("true") || raw.eq_ignore_ascii_case("false") {
        return None;
    }
    Some(raw.unquote_identifier().identifier_key())
}

pub(super) fn declarations(root: Node, source: &str, mut visit: impl FnMut(Node, Node, String)) {
    walk_with_ancestors(root, |n, path| {
        if n.kind() == "begin_end_block" {
            return false;
        }
        if matches!(
            n.kind(),
            "procedure_declaration"
                | "parameter"
                | "regular_variable_declaration"
                | "label_declaration"
        ) {
            let Some(scope) = path.iter().rev().find(|p| {
                matches!(
                    p.kind(),
                    "object_declaration" | "procedure_declaration" | "trigger_declaration"
                )
            }) else {
                return false;
            };
            let mut cursor = n.walk();
            for name in n.children_by_field_name("name", &mut cursor) {
                visit(
                    *scope,
                    n,
                    source[name.byte_range()]
                        .unquote_identifier()
                        .identifier_key(),
                );
            }
        }
        true
    });
}

fn local_procedure(n: Node, source: &str) -> bool {
    if n.kind() != "procedure_declaration" || !n.parent().is_some_and(|p| p.kind() == "object_body")
    {
        return false;
    }
    let mut cursor = n.walk();
    let mut modifiers = n
        .named_children(&mut cursor)
        .filter(|c| matches!(c.kind(), "attribute" | "member_modifier"));
    modifiers.next().is_some_and(|m| {
        m.kind() == "member_modifier" && source[m.byte_range()].eq_ignore_ascii_case("local")
    }) && modifiers.next().is_none()
}

pub(super) fn resolve(root: Node, source: &str, blocks: &[Node]) -> Option<Vec<Links>> {
    let key = |n: Node| source[n.byte_range()].unquote_identifier().identifier_key();
    let mut names = HashMap::new();
    let mut duplicate_local = false;
    // A duplicate or a non-callable declaration permanently blocks this name.
    let indices: HashMap<_, _> = blocks
        .iter()
        .enumerate()
        .map(|(i, b)| Some((b.parent()?.id(), i)))
        .collect::<Option<_>>()?;
    declarations(root, source, |scope, n, name| {
        let target = if local_procedure(n, source) {
            indices.get(&n.id()).copied()
        } else {
            None
        };
        names
            .entry((scope.id(), name))
            .and_modify(|v| {
                duplicate_local |= scope.kind() == "procedure_declaration";
                *v = None;
            })
            .or_insert(target);
    });

    // Register results before local renaming can hide a duplicate or a
    // shadow of a helper or built-in in the caller's frame.
    for block in blocks {
        let proc = block.parent()?;
        if let Some(result) = proc.child_by_field_name("return_var") {
            if names.insert((proc.id(), key(result)), None).is_some() {
                return None;
            }
        }
    }
    if duplicate_local {
        return None;
    }
    blocks
        .iter()
        .map(|&block| {
            let proc = block.parent()?;
            let object = binding::ancestors(block).find(|n| n.kind() == "object_declaration")?;
            let codeunit = key(object.child_by_field_name("kind")?) == "codeunit";
            let allow_abs = ![proc, object]
                .iter()
                .any(|scope| names.contains_key(&(scope.id(), "abs".into())));
            let mut calls = HashMap::new();
            al_syntax::walk_tree_until(block, &mut |n| {
                if n.kind() != "name" || !binding::is_call(n) {
                    return true;
                }
                let Some(name) = reference_key(&source[n.byte_range()]) else {
                    return false;
                };
                if name == "abs" && allow_abs {
                    return true;
                }
                if name == "round" {
                    return true; // Existing built-in shadow and precision checks apply.
                }
                if !codeunit || names.contains_key(&(proc.id(), name.clone())) {
                    return false;
                }
                let Some(&Some(target)) = names.get(&(object.id(), name.clone())) else {
                    return false;
                };
                calls.insert(name, target);
                true
            })
            .then_some(Links { calls, allow_abs })
        })
        .collect()
}

// Compile leaves first, once each. A pass can only consume programs from an
// earlier pass, so cycles and chains beyond eight calls fail without recursion.
pub(super) fn prepare<'a>(
    blocks: &[Node],
    source: &'a str,
    links: &[Links],
    allow_round: &[bool],
) -> Option<Vec<Rc<Program<'a>>>> {
    // Also bound fan-out across many callers sharing one large helper.
    let mut remaining = 16_384usize;
    let mut programs = vec![None; blocks.len()];
    for _ in 0..=8 {
        let mut ready = Vec::new();
        for (i, link) in links.iter().enumerate() {
            let calls = &link.calls;
            if programs[i].is_some() || calls.values().any(|&j| programs[j].is_none()) {
                continue;
            }
            let helpers = calls
                .iter()
                .map(|(name, &j)| Some((name.clone(), Rc::clone(programs[j].as_ref()?))))
                .collect::<Option<_>>()?;
            let program = Program::lower(blocks[i], source, allow_round[i], helpers)?;
            // Inlining can move a native call into a caller that shadows Abs.
            if !link.allow_abs && program.uses_abs() {
                return None;
            }
            remaining = remaining.checked_sub(program.inlined_instructions)?;
            ready.push((i, Rc::new(program)));
        }
        if ready.is_empty() {
            break;
        }
        for (i, program) in ready {
            programs[i] = Some(program);
        }
    }
    programs.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::super::rewrite::{compile_unit, ProcedureCounts};

    fn strict(unit: &str) -> Result<String, String> {
        compile_unit(unit, &mut ProcedureCounts::default(), true)
    }

    #[test]
    fn decimal_abs_requires_an_unambiguous_numeric_argument() {
        for call in [
            "Abs()",
            "Abs(A, A)",
            "Abs(Unknown)",
            "Abs(true)",
            "Abs('1')",
            "Abs(Missing(A))",
            "Abs(Random(10))",
            "Other.Abs(A)",
            "\"Abs\"(A)",
            "Abs(-2147483648)",
            "Abs(2147483647 + 1)",
            "Abs(0.123456789012345678)",
            "Abs(Round(A))",
        ] {
            let unit = format!("codeunit 50100 Probe {{ procedure Score(A: Decimal): Decimal begin exit({call}); end; }}");
            assert!(strict(&unit).is_err(), "{call}");
        }
        for body in [
            "procedure Score(A: Integer): Integer begin exit(Abs(A)); end;",
            "procedure Score(A: Decimal; Abs: Decimal): Decimal begin exit(Abs(A)); end;",
            "procedure Score(A: Decimal): Decimal var \"aBs\": Decimal; begin exit(Abs(A)); end;",
            "var Abs: Decimal; procedure Score(A: Decimal): Decimal begin exit(Abs(A)); end;",
            "procedure Score(Abs: Decimal): Decimal begin exit(Magnitude(Abs)); end;
             local procedure Magnitude(A: Decimal): Decimal begin exit(Abs(A)); end;",
            "procedure Score(A: Decimal): Decimal begin exit(Abs(Change(A))); end;
             local procedure Change(var A: Decimal): Decimal begin A := 0; exit(A); end;",
        ] {
            assert!(
                strict(&format!("codeunit 50100 Probe {{ {body} }}")).is_err(),
                "{body}"
            );
        }
    }

    #[test]
    fn decimal_abs_preserves_explicit_local_helper_binding() {
        let unit = r#"codeunit 50100 Probe {
            procedure Score(A: Decimal): Decimal begin exit(Abs(A) + "Abs"(A)); end;
            local procedure "aBs"(A: Decimal): Decimal begin exit(A - 1); end;
        }"#;
        let generated = strict(unit).unwrap();
        assert!(!generated.contains(":= Abs("));
        assert!(generated.contains(" - "));
    }

    #[test]
    fn helper_names_are_object_scoped_and_default_output_stays_typed() {
        let unit = r#"codeunit 50100 Probe {
            procedure Score(A: Integer): Integer begin exit("bOnUs"(A) + Bonus(A)); end;
            local procedure Bonus(A: Integer): Integer begin exit(A + 1); end;
            procedure Other(Bonus: Integer): Integer begin exit(Bonus); end;
        }
        codeunit 50101 Separate {
            local procedure Bonus(A: Decimal): Decimal begin exit(A * 2); end;
        }"#;
        let mut counts = ProcedureCounts::default();
        let mixed = compile_unit(unit, &mut counts, false).unwrap();
        assert_eq!((counts.typed, counts.bytecode), (1, 3));
        assert!(mixed.contains("\"bOnUs\"(A)"));
        assert!(!strict(unit).unwrap().contains("\"bOnUs\"(A)"));
    }

    #[test]
    fn rejects_unproven_targets_signatures_effects_and_cycles() {
        let valid = "codeunit 50100 Probe {
            procedure Score(A: Decimal): Decimal begin exit(Adjust(A)); end;
            local procedure Adjust(B: Decimal): Decimal begin exit(B); end;
        }";
        strict(valid).unwrap();
        for body in ["exit(B)", "Result := B", "Result := B; exit()"] {
            let named = valid
                .replace(
                    "Adjust(B: Decimal): Decimal",
                    "Adjust(B: Decimal) Result: Decimal",
                )
                .replace("exit(B)", body);
            strict(&named).unwrap();
        }
        for (from, to) in [
            ("local procedure", "procedure"),
            ("local procedure", "internal procedure"),
            ("local procedure", "[TryFunction] local procedure"),
            (
                "local procedure",
                "local procedure \"aDjUsT\"(): Decimal begin exit(1); end; local procedure",
            ),
            ("local procedure", "var Adjust: Decimal; local procedure"),
            ("Score(A: Decimal)", "Score(A: Decimal; Adjust: Decimal)"),
            (
                "begin exit(Adjust",
                "var \"aDjUsT\": Decimal; begin exit(Adjust",
            ),
            ("Adjust(A)", "Adjust()"),
            ("Adjust(A)", "Adjust(A, A)"),
            ("Adjust(A)", "Adjust(1)"),
            ("Adjust(A)", "Other.Adjust(A)"),
            ("Adjust(A)", "Unknown(A)"),
            ("Adjust(B: Decimal)", "Adjust(var B: Decimal)"),
            ("Adjust(B: Decimal)", "Adjust(B: Integer)"),
            ("Adjust(B: Decimal): Decimal", "Adjust(B: Integer): Integer"),
            (
                "Adjust(B: Decimal): Decimal",
                "Adjust(B: Decimal) b: Decimal",
            ),
            (
                "Score(A: Decimal): Decimal",
                "Score(A: Decimal) Adjust: Decimal",
            ),
            ("exit(B)", "Message('private'); exit(B)"),
            ("begin exit(B)", "var b: Decimal; begin exit(B)"),
            ("exit(B)", "exit(Adjust(B))"),
            ("exit(B)", "exit(Second(B))"),
            (
                "local procedure",
                "} codeunit 50101 Other { local procedure",
            ),
            ("exit(B)", "exit(Round(B))"),
        ] {
            let unit = valid.replace(from, to);
            assert_ne!(unit, valid);
            assert!(strict(&unit).is_err(), "{unit}");
        }
        let cycle = valid.replace("exit(B); end;", "exit(Second(B)); end; local procedure Second(C: Decimal): Decimal begin exit(Adjust(C)); end;");
        assert!(strict(&cycle).is_err());
    }

    #[test]
    fn caps_depth_frame_size_and_expanded_instructions() {
        let chain = |depth, duplicate| {
            let mut unit = String::from("codeunit 50100 Probe {");
            for i in 0..depth {
                let call = format!("F{}()", i + 1);
                let expr = if duplicate {
                    format!("{call} + {call}")
                } else {
                    call
                };
                unit.push_str(&format!(
                    "local procedure F{i}(): Integer begin exit({expr}); end;"
                ));
            }
            format!("{unit} local procedure F{depth}(): Integer begin exit(1); end; }}")
        };
        strict(&chain(8, false)).unwrap();
        assert!(strict(&chain(9, false)).is_err());
        strict(&chain(6, true)).unwrap();
        assert!(strict(&chain(7, true)).is_err());
        let mut fanout = chain(6, true);
        fanout.pop();
        for i in 0..45 {
            fanout.push_str(&format!(
                "procedure Caller{i}(): Integer begin exit(F0()); end;"
            ));
        }
        fanout.push('}');
        assert!(strict(&fanout).is_err());
        let frame = |n| {
            let vars = (0..n)
                .map(|i| format!("V{i}"))
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "codeunit 50100 Probe {{ procedure Score(): Integer begin exit(F() + F()); end;
                local procedure F(): Integer var {vars}: Integer; begin exit(V0); end; }}"
            )
        };
        strict(&frame(32)).unwrap();
        assert!(strict(&frame(33)).is_err());
    }
}
