//! Lower structured AL to a graph of basic blocks. The package still contains
//! AL, so its compiler can evaluate each expression in the original type and
//! precedence context. The syntax crate has no control-flow emitter.

use std::fmt::Write;
use tree_sitter::Node;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct State(usize);

const DONE: State = State(0);

#[derive(Clone, Copy)]
struct Loop {
    test: State,
    after: State,
}

#[derive(Debug, PartialEq, Eq)]
enum Block<'a> {
    Step(&'a str, State),
    Return(Option<&'a str>),
    Branch(&'a str, State, State),
    Switch(&'a str, Vec<(&'a str, State)>, State),
}

struct Graph<'a> {
    source: &'a str,
    blocks: Vec<Block<'a>>,
}

const INVALID: &str = "Malformed AL procedure body.";

pub(super) fn lower(block: Node<'_>, source: &str, pc: &str) -> Result<String, String> {
    if block.kind() != "begin_end_block"
        || block.has_error()
        || !al_syntax::walk_tree_until(block, &mut |n| !n.is_extra())
    {
        return Err(INVALID.into());
    }
    let mut graph = Graph {
        source,
        blocks: Vec::new(),
    };
    let entry = graph.compile(block, DONE, None, 0)?;
    Ok(graph.emit(entry, pc))
}

fn child<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    let found = node.named_children(&mut cursor).find(|n| n.kind() == kind);
    found
}

impl<'a> Graph<'a> {
    fn add(&mut self, block: Block<'a>) -> State {
        self.blocks.push(block);
        State(self.blocks.len())
    }

    fn span(&self, node: Option<Node<'_>>, kind: &str) -> Result<&'a str, String> {
        node.filter(|n| n.kind() == kind)
            .and_then(|n| self.source.get(n.byte_range()))
            .ok_or_else(|| INVALID.into())
    }

    // Build backwards. Each statement knows where normal completion leads,
    // even when the following statement immediately breaks or continues.
    fn compile(
        &mut self,
        node: Node<'_>,
        next: State,
        context: Option<Loop>,
        depth: usize,
    ) -> Result<State, String> {
        if depth > 96 {
            return Err("Procedure nesting exceeds the lowering limit.".into());
        }
        let descend = |graph: &mut Self, n: Option<Node<'_>>, to| match n {
            Some(n) => graph.compile(n, to, context, depth + 1),
            None => Ok(to),
        };
        let field = |name: &str| node.child_by_field_name(name);
        match node.kind() {
            "begin_end_block" => descend(self, child(node, "statement_list"), next),
            "statement_list" => {
                let mut entry = next;
                let mut cursor = node.walk();
                let parts: Vec<_> = node.named_children(&mut cursor).collect();
                for part in parts.into_iter().rev() {
                    match part.kind() {
                        "semicolon" => (),
                        "statement" => entry = descend(self, Some(part), entry)?,
                        _ => return Err(INVALID.into()),
                    }
                }
                Ok(entry)
            }
            "statement" if node.named_child_count() == 1 => {
                descend(self, node.named_child(0), next)
            }
            "expression_statement" => {
                let expression = self.span(node.named_child(0), "expression")?;
                Ok(self.add(Block::Step(expression, next)))
            }
            "exit_statement" => {
                let value =
                    child(node, "argument_list").and_then(|args| child(args, "expression_list"));
                let result = match value {
                    None => None,
                    Some(list) if list.named_child_count() == 1 => {
                        Some(self.span(list.named_child(0), "expression")?)
                    }
                    _ => return Err("An exit can return at most one value.".into()),
                };
                Ok(self.add(Block::Return(result)))
            }
            "if_statement" | "empty_if_statement" => {
                let condition = self.span(field("condition"), "expression")?;
                let yes = descend(self, field("consequence"), next)?;
                let no = descend(self, field("alternative"), next)?;
                Ok(self.add(Block::Branch(condition, yes, no)))
            }
            "case_statement" => {
                // Delegate label matching to AL. Repeated ifs could evaluate
                // a selector with side effects more than once.
                let value = self.span(field("value"), "expression")?;
                let mut arms = Vec::new();
                let mut cursor = node.walk();
                for arm in node
                    .named_children(&mut cursor)
                    .filter(|n| n.kind() == "case_branch")
                {
                    let labels = self.span(arm.child_by_field_name("labels"), "case_label_list")?;
                    let entry = descend(self, arm.child_by_field_name("body"), next)?;
                    arms.push((labels, entry));
                }
                let default = descend(self, field("else_body"), next)?;
                Ok(self.add(Block::Switch(value, arms, default)))
            }
            "while_statement" | "repeat_statement" => {
                let condition = self.span(field("condition"), "expression")?;
                // Reserve the test before compiling any backwards edges.
                let test = self.add(Block::Branch(condition, next, next));
                let inside = Some(Loop { test, after: next });
                let pre_test = node.kind() == "while_statement";
                let body = if pre_test {
                    field("body")
                } else {
                    child(node, "statement_list")
                };
                let start = match body {
                    Some(n) => self.compile(n, test, inside, depth + 1)?,
                    None => test,
                };
                let (yes, no) = if pre_test {
                    (start, next)
                } else {
                    (next, start)
                };
                self.blocks[test.0 - 1] = Block::Branch(condition, yes, no);
                Ok(if pre_test { test } else { start })
            }
            "break_statement" | "continue_statement" => {
                let target = context.ok_or("Loop control outside a supported loop.")?;
                Ok(if node.kind() == "break_statement" {
                    target.after
                } else {
                    target.test
                })
            }
            _ => Err(format!("Unsupported AL statement kind '{}'.", node.kind())),
        }
    }

    fn emit(&self, entry: State, pc: &str) -> String {
        let mut out = format!("begin\n    {pc} := {};\n", entry.0);
        if !self.blocks.is_empty() {
            writeln!(out, "    while {pc} <> 0 do\n        case {pc} of").unwrap();
            for (index, block) in self.blocks.iter().enumerate() {
                writeln!(out, "            {}:", index + 1).unwrap();
                match block {
                    Block::Step(expr, to) => {
                        writeln!(out, "                begin\n                    {expr};\n                    {pc} := {};\n                end;", to.0).unwrap();
                    }
                    Block::Return(Some(value)) => {
                        writeln!(out, "                exit({value});").unwrap()
                    }
                    Block::Return(None) => writeln!(out, "                exit;").unwrap(),
                    Block::Branch(condition, yes, no) => {
                        writeln!(out, "                if {condition} then\n                    {pc} := {}\n                else\n                    {pc} := {};", yes.0, no.0).unwrap();
                    }
                    Block::Switch(value, arms, default) => {
                        writeln!(out, "                case {value} of").unwrap();
                        for (labels, to) in arms {
                            writeln!(out, "                    {labels}: {pc} := {};", to.0)
                                .unwrap();
                        }
                        writeln!(out, "                else\n                    {pc} := {};\n                end;", default.0).unwrap();
                    }
                }
            }
            out.push_str("        end;\n");
        }
        out.push_str("end");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_syntax::AlParser;

    fn unit(body: &str) -> String {
        format!("codeunit 50101 Probe {{ procedure RunIt(): Integer var PcNo: Integer; {body}; }}")
    }

    fn parsed(body: &str, check: impl FnOnce(Node<'_>, &str)) {
        let source = unit(&format!("begin {body} end"));
        let parsed = AlParser::parse_quick(&source);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let object = child(parsed.tree.root_node(), "object_declaration").unwrap();
        let members = child(object, "object_body").unwrap();
        let procedure = child(members, "procedure_declaration").unwrap();
        check(child(procedure, "begin_end_block").unwrap(), &source)
    }

    fn generated(body: &str) -> String {
        let mut output = String::new();
        parsed(body, |block, source| {
            output = lower(block, source, "PcNo").unwrap();
        });
        let rebuilt = AlParser::parse_quick(&unit(&output));
        assert!(rebuilt.errors.is_empty(), "{:?}\n{output}", rebuilt.errors);
        assert!(output.ends_with("end"));
        output
    }

    #[test]
    fn preserves_expression_order_and_joins_both_arms() {
        let output =
            generated("if CheckIt() then A := X + Y * 3 else A := -Y; Log('x''y; λ', A); exit(A);");
        assert_eq!(output.matches("CheckIt()").count(), 1);
        assert_eq!(output.matches("Log('x''y; λ', A);").count(), 1);
        let flat = output.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("if CheckIt() then PcNo := 3 else PcNo := 4;"));
        assert!(flat.contains("3: begin A := X + Y * 3; PcNo := 2;"));
        assert!(flat.contains("4: begin A := -Y; PcNo := 2;"));
        assert!(flat.contains("2: begin Log('x''y; λ', A); PcNo := 1;"));
        assert!(flat.contains("1: exit(A);"));
    }

    #[test]
    fn nested_loops_resolve_break_and_continue_to_the_innermost_test_or_successor() {
        let body = "repeat while Inner() do begin if Done() then break; continue; end;
                    if Again() then continue; Log(); until Finished(); exit(1);";
        parsed(body, |block, source| {
            let mut graph = Graph {
                source,
                blocks: Vec::new(),
            };
            let entry = graph.compile(block, DONE, None, 0).unwrap();
            assert_eq!(entry, State(5));
            assert_eq!(
                graph.blocks,
                vec![
                    Block::Return(Some("1")),
                    Block::Branch("Finished()", State(1), State(5)),
                    Block::Step("Log()", State(2)),
                    Block::Branch("Again()", State(2), State(3)),
                    Block::Branch("Inner()", State(6), State(4)),
                    Block::Branch("Done()", State(4), State(5)),
                ]
            );
        });
        let output = generated(body);
        assert!(!output.contains("continue") && !output.contains("break"));
    }

    #[test]
    fn case_evaluates_selector_once_and_preserves_else_sequence() {
        let output = generated("case V() of 1, 2: exit(3); else Log(); exit; end;")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(output.matches("V()").count(), 1);
        assert!(output.contains("case V() of 1, 2: PcNo := 1; else PcNo := 3; end;"));
        assert!(output.contains("1: exit(3); 2: exit; 3: begin Log(); PcNo := 2;"));
    }

    #[test]
    fn empty_body_terminates_and_empty_loop_still_tests() {
        assert_eq!(generated(""), "begin\n    PcNo := 0;\nend");
        let output = generated("while NextItem() do;")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(output.contains("if NextItem() then PcNo := 1 else PcNo := 0;"));
    }

    #[test]
    fn unsupported_flow_or_unprocessed_source_fails_without_echoing_text() {
        for body in [
            "for SecretIndex := 1 to 10 do SecretCall();",
            "foreach SecretIndex in SecretItems do SecretCall();",
            "break;",
            "continue;",
            "exit(SecretA, SecretB);",
            "Log(/*Secret*/1);",
        ] {
            parsed(body, |block, source| {
                let error = lower(block, source, "PcNo").unwrap_err();
                assert!(!error.contains("Secret"));
            });
        }
    }
}
