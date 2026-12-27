//! A small, closed Integer instruction set. AL has no portable executable
//! section for an ordinary package. Emit immutable instructions as numeric
//! initialisers and let native AL Integer operations perform the arithmetic.
//! This is inspectable code, not a security boundary.

use al_syntax::IdentifierText;
use std::fmt::Write;
use tree_sitter::Node;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
enum Op {
    Push = 1,
    Load,
    Store,
    Add,
    Sub,
    Mul,
    Mod,
    Neg,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Jump,
    Return,
    Div,
}

use Op::*;

struct Program<'a> {
    source: &'a str,
    slots: Vec<&'a str>,
    code: Vec<(Op, i32)>,
}

fn children(n: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = n.walk();
    n.named_children(&mut cursor).collect()
}

fn only(n: Node<'_>) -> Option<Node<'_>> {
    (n.named_child_count() == 1).then(|| n.named_child(0))?
}

fn key(name: &str) -> String {
    name.unquote_identifier().identifier_key()
}

impl<'a> Program<'a> {
    fn text(&self, node: Node<'_>) -> &'a str {
        &self.source[node.byte_range()]
    }

    fn slot(&self, name: Node<'_>) -> Option<i32> {
        let name = key(self.text(name));
        self.slots
            .iter()
            .position(|s| key(s) == name)
            .map(|i| (i + 1) as i32)
    }

    fn declare(&mut self, decl: Node<'_>) -> Option<()> {
        if !self
            .text(decl.child_by_field_name("type")?)
            .eq_ignore_ascii_case("Integer")
            || decl.child_by_field_name("assign").is_some()
            || children(decl).iter().any(|n| n.kind() == "kw_var")
        {
            return None;
        }
        let mut cursor = decl.walk();
        for name in decl.children_by_field_name("name", &mut cursor) {
            if self.slots.len() == 64 || self.slot(name).is_some() {
                return None;
            }
            self.slots.push(self.text(name));
        }
        Some(())
    }

    fn build(block: Node<'_>, source: &'a str) -> Option<Self> {
        let proc = block.parent()?;
        if block.kind() != "begin_end_block"
            || proc.kind() != "procedure_declaration"
            || proc.byte_range().len() > 16_384
            || proc.end_byte() > source.len()
            || proc.has_error()
            || proc.child_by_field_name("return_var").is_some()
            || !source[proc.child_by_field_name("return_type")?.byte_range()]
                .eq_ignore_ascii_case("Integer")
            || !al_syntax::walk_tree_until(proc, &mut |n| !n.is_extra())
        {
            return None;
        }
        let mut p = Self {
            source,
            slots: Vec::new(),
            code: Vec::new(),
        };
        for param in children(proc.child_by_field_name("parameters")?) {
            if param.kind() == "parameter" {
                p.declare(param)?;
            }
        }
        for section in children(proc) {
            if section.kind() != "var_section" {
                continue;
            }
            for var in children(section) {
                if var.kind() == "kw_var" {
                    continue;
                }
                let decl = only(var)?;
                if decl.kind() != "regular_variable_declaration" {
                    return None;
                }
                p.declare(decl)?;
            }
        }
        p.statement(block, 0)?;
        if p.code.len() > 512 || !p.code.iter().any(|(op, _)| *op == Return) {
            return None;
        }
        Some(p)
    }

    // Tree-sitter represents infix operators as a flat sequence. Split at
    // the last weakest operator so subtraction and MOD remain left-associative.
    // Each accepted expression leaves exactly one new value on the stack.
    fn expression(&mut self, parts: &[Node<'_>], depth: usize) -> Option<()> {
        if depth > 48 {
            return None;
        }
        match parts {
            [n] => match n.kind() {
                "unary_expression" if n.named_child_count() == 2 => {
                    let sign = self.text(n.named_child(0)?);
                    self.expression(&[n.named_child(1)?], depth + 1)?;
                    match sign {
                        "-" => self.code.push((Neg, 0)),
                        "+" => (),
                        _ => return None,
                    }
                }
                "unary_expression"
                | "postfix_expression"
                | "primary_expression"
                | "parenthesized_expression" => self.expression(&[only(*n)?], depth + 1)?,
                "expression" => self.expression(&children(*n), depth + 1)?,
                "name" => self.code.push((Load, self.slot(*n)?)),
                "integer" => self.code.push((Push, self.text(*n).parse::<i32>().ok()?)),
                _ => return None,
            },
            _ => {
                let mut split = None;
                for i in (1..parts.len()).step_by(2).rev() {
                    let op = match self.text(parts[i]) {
                        "+" => Add,
                        "-" => Sub,
                        "*" => Mul,
                        s if s.eq_ignore_ascii_case("mod") => Mod,
                        s if s.eq_ignore_ascii_case("div") => Div,
                        _ => return None,
                    };
                    if matches!(op, Add | Sub) {
                        split = Some((i, op));
                        break;
                    }
                    split.get_or_insert((i, op));
                }
                let (i, op) = split?;
                self.expression(&parts[..i], depth + 1)?;
                self.expression(&parts[i + 1..], depth + 1)?;
                self.code.push((op, 0));
            }
        }
        Some(())
    }

    fn counted_loop(&mut self, n: Node<'_>, depth: usize) -> Option<()> {
        let field = |name: &str| n.child_by_field_name(name);
        if self.text(field("assign")?) != ":=" {
            return None;
        }
        let counter = self.slot(field("iterator")?)?;
        let (in_range, can_step, step) = match field("direction")?.kind() {
            "kw_to" => (Le, Lt, Add),
            "kw_downto" => (Ge, Gt, Sub),
            _ => return None,
        };

        // Only a signed literal can be reused as an immediate without
        // resampling a mutable stop expression. The server fixtures do not
        // establish behaviour when stepping past the Integer limits.
        let text = self.text(field("to")?);
        let digits = text.strip_prefix(['-', '+']).unwrap_or(text).trim_start();
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let magnitude = digits.parse::<i32>().ok()?;
        let stop = if text.starts_with('-') {
            -magnitude
        } else {
            magnitude
        };
        if stop == i32::MAX && step == Add {
            return None;
        }

        // runtime_server.txt stmt.for.empty, stmt.for.after, stmt.for.downto:
        // assign the start even for an empty range and never advance beyond
        // the final in-range value. A back edge goes straight to the body.
        self.expression(&[field("from")?], 0)?;
        self.code.extend([
            (Store, counter),
            (Load, counter),
            (Push, stop),
            (in_range, 0),
        ]);
        let body = self.code.len();
        if let Some(statement) = field("body") {
            self.statement(statement, depth + 1)?;
        }
        // All accepted writes, including nested loops, use Store. No var
        // aliases or calls can mutate the counter behind the evaluator.
        if self.code[body..].contains(&(Store, counter)) {
            return None;
        }
        self.code
            .extend([(Load, counter), (Push, stop), (can_step, 0)]);
        let advance = self.code.len();
        self.code.extend([
            (Load, counter),
            (Push, 1),
            (step, 0),
            (Store, counter),
            (Jump, body as i32 + 1),
        ]);
        let after = self.code.len() as i32 + 1;
        self.code[body - 1].1 = after;
        self.code[advance - 1].1 = after;
        Some(())
    }

    fn statement(&mut self, n: Node<'_>, depth: usize) -> Option<()> {
        if depth > 48 {
            return None;
        }
        let field = |name: &str| n.child_by_field_name(name);
        match n.kind() {
            "for_statement" => self.counted_loop(n, depth)?,
            "statement" => self.statement(only(n)?, depth + 1)?,
            "begin_end_block" | "statement_list" => {
                for part in children(n) {
                    if !matches!(part.kind(), "kw_begin" | "kw_end" | "semicolon") {
                        self.statement(part, depth + 1)?;
                    }
                }
            }
            "exit_statement" => {
                let args = children(n)
                    .into_iter()
                    .find(|c| c.kind() == "argument_list")?;
                self.expression(&[only(only(args)?)?], 0)?;
                self.code.push((Return, 0));
            }
            "expression_statement" => {
                let parts = children(only(n)?);
                let compound = match self.text(*parts.get(1)?) {
                    ":=" => None,
                    "+=" => Some(Add),
                    "-=" => Some(Sub),
                    "*=" => Some(Mul),
                    _ => return None,
                };
                // A member assignment must not alias a quoted local such as
                // "Record.Amount" simply because its spelling matches.
                let name = only(only(only(parts[0])?)?)?;
                if name.kind() != "name" {
                    return None;
                }
                let target = self.slot(name)?;
                if compound.is_some() {
                    self.code.push((Load, target));
                }
                self.expression(&parts[2..], 0)?;
                if let Some(op) = compound {
                    self.code.push((op, 0));
                }
                self.code.push((Store, target));
            }
            "if_statement" | "while_statement" | "repeat_statement" => {
                let start = self.code.len();
                if n.kind() == "repeat_statement" {
                    if let Some(body) = children(n)
                        .into_iter()
                        .find(|c| c.kind() == "statement_list")
                    {
                        self.statement(body, depth + 1)?;
                    }
                }
                let parts = children(field("condition")?);
                let (i, test) = parts.iter().enumerate().find_map(|(i, n)| {
                    let op = match self.text(*n) {
                        "=" => Eq,
                        "<>" => Ne,
                        "<" => Lt,
                        "<=" => Le,
                        ">" => Gt,
                        ">=" => Ge,
                        _ => return None,
                    };
                    Some((i, op))
                })?;
                self.expression(&parts[..i], 0)?;
                self.expression(&parts[i + 1..], 0)?;
                // Comparisons consume both operands and jump on false.
                if n.kind() == "repeat_statement" {
                    self.code.push((test, start as i32 + 1));
                    return Some(());
                }
                let branch = self.code.len();
                self.code.push((test, 0));
                if n.kind() == "while_statement" {
                    self.statement(field("body")?, depth + 1)?;
                    self.code.push((Jump, start as i32 + 1));
                    self.code[branch].1 = self.code.len() as i32 + 1;
                } else {
                    self.statement(field("consequence")?, depth + 1)?;
                    if let Some(other) = field("alternative") {
                        let join = self.code.len();
                        self.code.push((Jump, 0));
                        self.code[branch].1 = self.code.len() as i32 + 1;
                        self.statement(other, depth + 1)?;
                        self.code[join].1 = self.code.len() as i32 + 1;
                    } else {
                        self.code[branch].1 = self.code.len() as i32 + 1;
                    }
                }
            }
            _ => return None,
        }
        Some(())
    }
}

pub(super) fn compile(
    block: Node<'_>,
    source: &str,
    pc: &str,
    fresh: &mut dyn FnMut() -> String,
) -> Option<(String, String)> {
    let program = Program::build(block, source)?;
    let (sp, arg, scratch, ops, args, cells) =
        (fresh(), fresh(), fresh(), fresh(), fresh(), fresh());
    let count = program.code.len();
    let base = program.slots.len();
    // Slots occupy the bottom of the frame. Every statement consumes its
    // operands, including both paths of a branch, so loops have zero net
    // stack effect. Each instruction pushes at most one cell.
    let size = base + count;
    let vars = format!(
        "{ops}: array[{count}] of Integer;\n{args}: array[{count}] of Integer;\n\
         {cells}: array[{size}] of Integer;\n{sp}: Integer;\n{arg}: Integer;\n{scratch}: Integer;\n"
    );
    let mut out = String::from("begin\n");
    for (i, name) in program.slots.iter().enumerate() {
        writeln!(out, "    {cells}[{}] := {name};", i + 1).ok()?;
    }
    for (i, &(op, operand)) in program.code.iter().enumerate() {
        writeln!(out, "    {ops}[{}] := {};", i + 1, op as u8).ok()?;
        if operand != 0 {
            writeln!(out, "    {args}[{}] := {operand};", i + 1).ok()?;
        }
    }
    writeln!(out, "    {sp} := {base};\n    {pc} := 1;\n    while {pc} <= {count} do begin\n        {arg} := {args}[{pc}];\n        {scratch} := {ops}[{pc}];\n        {pc} := {pc} + 1;\n        case {scratch} of").ok()?;
    let top = format!("{cells}[{sp}]");
    let pop = format!("{scratch} := {top}; {sp} := {sp} - 1;");
    for op in [
        Push, Load, Store, Add, Sub, Mul, Mod, Neg, Eq, Ne, Lt, Le, Gt, Ge, Jump, Return, Div,
    ] {
        if !program.code.iter().any(|&(used, _)| used == op) {
            continue;
        }
        let body = match op {
            Push => format!("{sp} := {sp} + 1; {top} := {arg};"),
            Load => format!("{sp} := {sp} + 1; {top} := {cells}[{arg}];"),
            Store => format!("{cells}[{arg}] := {top}; {sp} := {sp} - 1;"),
            Neg => format!("{top} := -{top};"),
            Jump => format!("{pc} := {arg};"),
            Return => format!("exit({top});"),
            Add | Sub | Mul | Mod | Div => {
                let symbol = match op {
                    Add => "+",
                    Sub => "-",
                    Mul => "*",
                    Div => "div",
                    _ => "mod",
                };
                format!("{pop} {top} := {top} {symbol} {scratch};")
            }
            Eq | Ne | Lt | Le | Gt | Ge => {
                let inverse = match op {
                    Eq => "<>",
                    Ne => "=",
                    Lt => ">=",
                    Le => ">",
                    Gt => "<=",
                    _ => "<",
                };
                format!("{pop} if {top} {inverse} {scratch} then {pc} := {arg}; {sp} := {sp} - 1;")
            }
        };
        writeln!(out, "            {}: begin {body} end;", op as u8).ok()?;
    }
    out.push_str("        end;\n    end;\nend");
    Some((vars, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_syntax::AlParser;

    fn check(proc: &str, verify: impl FnOnce(Node<'_>, &str)) {
        let unit = format!("codeunit 50101 Probe {{ {proc} }}");
        let parsed = AlParser::parse_quick(&unit);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let body = parsed
            .tree
            .root_node()
            .named_child(0)
            .unwrap()
            .child_by_field_name("body")
            .unwrap()
            .named_child(0)
            .unwrap();
        let block = children(body)
            .into_iter()
            .find(|n| n.kind() == "begin_end_block")
            .unwrap();
        verify(block, &unit);
    }

    #[test]
    fn score_has_balanced_branch_targets_and_reparsable_evaluator() {
        let signature = "procedure Score(Input: Integer): Integer var Total, I: Integer;";
        check(
            &format!(
                "{signature} begin
            I := 1;
            while I <= Input do begin
                if (I mod 2) = 0 then Total := Total + I * 2 else Total := Total + I;
                I := I + 1;
            end;
            exit(Total + 2);
        end;"
            ),
            |block, source| {
                let p = Program::build(block, source).unwrap();
                assert_eq!(p.slots, ["Input", "Total", "I"]);
                assert_eq!(
                    p.code,
                    [
                        (Push, 1),
                        (Store, 3),
                        (Load, 3),
                        (Load, 1),
                        (Le, 27),
                        (Load, 3),
                        (Push, 2),
                        (Mod, 0),
                        (Push, 0),
                        (Eq, 18),
                        (Load, 2),
                        (Load, 3),
                        (Push, 2),
                        (Mul, 0),
                        (Add, 0),
                        (Store, 2),
                        (Jump, 22),
                        (Load, 2),
                        (Load, 3),
                        (Add, 0),
                        (Store, 2),
                        (Load, 3),
                        (Push, 1),
                        (Add, 0),
                        (Store, 3),
                        (Jump, 3),
                        (Load, 2),
                        (Push, 2),
                        (Add, 0),
                        (Return, 0)
                    ]
                );
                let mut i = 0;
                let (vars, body) = compile(block, source, "PcNo", &mut || {
                    i += 1;
                    format!("Tmp{i}")
                })
                .unwrap();
                assert!(body.contains(":= Input;"));
                assert!(!body.contains("Total +") && !body.contains("I mod"));
                check(
                    &format!("{signature} PcNo: Integer; {vars} {body};"),
                    |_, _| {},
                );
            },
        );
    }

    #[test]
    fn preserves_operand_order_integer_precedence_and_associativity() {
        check(
            "procedure Calc(A: Integer; B: Integer): Integer begin exit(A - B - 2 * (A + B)); end;",
            |block, source| {
                assert_eq!(
                    Program::build(block, source).unwrap().code,
                    [
                        (Load, 1),
                        (Load, 2),
                        (Sub, 0),
                        (Push, 2),
                        (Load, 1),
                        (Load, 2),
                        (Add, 0),
                        (Mul, 0),
                        (Sub, 0),
                        (Return, 0)
                    ]
                );
            },
        );
    }

    #[test]
    fn repeat_branches_back_to_its_first_instruction_after_compound_updates() {
        check(
            "procedure F(A: Integer; B: Integer): Integer begin
            A := 1;
            repeat
                A += B DiV 2 * 3;
                B -= 1;
                A *= B + 2;
            until B <= 0;
            exit(A);
        end;",
            |block, source| {
                assert_eq!(
                    Program::build(block, source).unwrap().code,
                    [
                        (Push, 1),
                        (Store, 1),
                        (Load, 1),
                        (Load, 2),
                        (Push, 2),
                        (Div, 0),
                        (Push, 3),
                        (Mul, 0),
                        (Add, 0),
                        (Store, 1),
                        (Load, 2),
                        (Push, 1),
                        (Sub, 0),
                        (Store, 2),
                        (Load, 1),
                        (Load, 2),
                        (Push, 2),
                        (Add, 0),
                        (Mul, 0),
                        (Store, 1),
                        (Load, 2),
                        (Push, 0),
                        (Le, 3),
                        (Load, 1),
                        (Return, 0)
                    ]
                );
                assert_eq!((Return as u8, Div as u8), (16, 17));
                let mut i = 0;
                let (vars, body) = compile(block, source, "PcNo", &mut || {
                    i += 1;
                    format!("Tmp{i}")
                })
                .unwrap();
                assert!(body.contains(" div "));
                check(&format!("procedure F(A: Integer; B: Integer): Integer var PcNo: Integer; {vars} {body};"), |_, _| {});
            },
        );
    }

    #[test]
    fn counted_loops_bind_start_and_check_before_advancing() {
        for (from, direction, stop, range, guard, step) in [
            (1_i32, "to", 3, Le, Lt, Add),
            (5, "downto", 3, Ge, Gt, Sub),
            (5, "to", 3, Le, Lt, Add),
            (1, "downto", 3, Ge, Gt, Sub),
            (-2, "downto", -2, Ge, Gt, Sub),
        ] {
            let proc = format!(
                "procedure F(StartAt: Integer): Integer var I, S: Integer;
                begin for I := StartAt + ({from}) {direction} {stop} do S += I; exit(I); end;"
            );
            check(&proc, |block, source| {
                let p = Program::build(block, source).unwrap();
                let mut expected = vec![(Load, 1), (Push, from.abs())];
                if from < 0 {
                    expected.push((Neg, 0));
                }
                expected.push((Add, 0));
                let first = expected.len() as i32 + 5;
                let after = first + 12;
                expected.extend([
                    (Store, 2),
                    (Load, 2),
                    (Push, stop),
                    (range, after),
                    (Load, 3),
                    (Load, 2),
                    (Add, 0),
                    (Store, 3),
                    (Load, 2),
                    (Push, stop),
                    (guard, after),
                    (Load, 2),
                    (Push, 1),
                    (step, 0),
                    (Store, 2),
                    (Jump, first),
                    (Load, 2),
                    (Return, 0),
                ]);
                assert_eq!(p.code, expected);
            });
        }
    }

    #[test]
    fn counted_loops_reject_mutable_bounds_extremes_and_counter_writes() {
        for header_and_body in [
            "1 to S do S += I",
            "1 to 2 + 3 do S += I",
            "1 to 2147483647 do S += I",
            "1 downto -2147483648 do S += I",
            "1 to 3 do if S > 1 then i += 1",
            "1 to 3 do for I := 2 downto 1 do S += I",
            "1 to 3 do break",
        ] {
            let proc = format!(
                "procedure F(): Integer var I, S: Integer;
                begin for I := {header_and_body}; exit(I); end;"
            );
            check(&proc, |block, source| {
                assert!(Program::build(block, source).is_none(), "{header_and_body}");
            });
        }
    }

    #[test]
    fn declines_aliases_unknown_types_calls_and_oversized_input_before_allocating_names() {
        let large = "A := A + 1;".repeat(160);
        for proc in [
            "procedure F(var A: Integer): Integer begin exit(A); end;",
            "procedure F(A: Decimal): Integer begin exit(A); end;",
            "procedure F(A: Integer): Integer var a: Integer; begin exit(A); end;",
            "procedure F(A: Integer): Integer begin exit(A + B); end;",
            "procedure F(A: Integer): Integer begin exit(A + G()); end;",
            "procedure F(A: Integer): Integer begin exit(A / 2); end;",
            "procedure F(A: Integer): Integer begin A /= 2; exit(A); end;",
            "procedure F(A: Integer): Integer begin A += G(); exit(A); end;",
            "procedure F(A: Integer): Integer begin repeat A -= 1 until Done(); exit(A); end;",
            r#"procedure F("Obj.A": Integer): Integer begin Obj.A *= 2; exit(1); end;"#,
            r#"procedure F("Obj.A": Integer): Integer begin Obj.A := 1; exit(1); end;"#,
            "procedure F(A: Integer): Integer begin exit(2147483648); end;",
            &format!("procedure F(A: Integer): Integer begin {large} exit(A); end;"),
        ] {
            check(proc, |block, source| {
                assert!(compile(block, source, "PcNo", &mut || panic!(
                    "unexpected allocation"
                ))
                .is_none());
            });
        }
    }
}
