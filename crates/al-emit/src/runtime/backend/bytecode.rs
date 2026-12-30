//! A small, closed numeric instruction set. AL has no portable executable
//! section for an ordinary package. Emit immutable instructions as numeric
//! initialisers and let native AL operations perform the arithmetic.
//! This is inspectable code, not a security boundary.

use super::helpers::reference_key;
use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
    rc::Rc,
};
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
    DivideDecimal,
    RoundNearest,
    RoundDown,
    RoundUp,
    ReturnTrue,
    ReturnFalse,
    Abs,
}

use Op::*;

const MAX_SLOTS: usize = 64;
const MAX_INSTRUCTIONS: usize = 512;
const MAX_PREDICATES: usize = 8;
const MAX_EXPRESSION_DEPTH: usize = 48;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Number {
    Integer,
    Decimal,
}

impl Number {
    fn name(self) -> &'static str {
        match self {
            Self::Integer => "Integer",
            Self::Decimal => "Decimal",
        }
    }
}

pub(super) struct Program<'a> {
    helpers: HashMap<String, Rc<Program<'a>>>,
    parameters: usize,
    frame_slots: usize,
    pub(super) inlined_instructions: usize,
    source: &'a str,
    number: Number,
    predicate: bool,
    implicit_result: Option<(Op, i32)>,
    slots: Vec<&'a str>,
    data: Vec<String>,
    code: Vec<(Op, i32)>,
}

fn children(n: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = n.walk();
    n.named_children(&mut cursor).collect()
}

fn only(n: Node<'_>) -> Option<Node<'_>> {
    (n.named_child_count() == 1).then(|| n.named_child(0))?
}

impl<'a> Program<'a> {
    fn text(&self, node: Node<'_>) -> &'a str {
        &self.source[node.byte_range()]
    }

    fn slot(&self, name: Node<'_>) -> Option<i32> {
        let name = reference_key(self.text(name))?;
        self.slots
            .iter()
            .position(|s| reference_key(s).as_ref() == Some(&name))
            .map(|i| (i + 1) as i32)
    }

    fn add_slot(&mut self, name: Node<'_>) -> Option<i32> {
        reference_key(self.text(name))?;
        if self.slots.len() == MAX_SLOTS || self.slot(name).is_some() {
            return None;
        }
        self.slots.push(self.text(name));
        Some(self.slots.len() as i32)
    }

    fn declare(&mut self, decl: Node<'_>) -> Option<()> {
        if !self
            .text(decl.child_by_field_name("type")?)
            .eq_ignore_ascii_case(self.number.name())
            || decl.child_by_field_name("assign").is_some()
            || children(decl).iter().any(|n| n.kind() == "kw_var")
        {
            return None;
        }
        let mut cursor = decl.walk();
        for name in decl.children_by_field_name("name", &mut cursor) {
            self.add_slot(name)?;
        }
        Some(())
    }

    #[cfg(test)]
    fn build(block: Node<'_>, source: &'a str) -> Option<Self> {
        Self::lower(block, source, true, HashMap::new())
    }

    pub(super) fn lower(
        block: Node<'_>,
        source: &'a str,
        allow_round: bool,
        helpers: HashMap<String, Rc<Self>>,
    ) -> Option<Self> {
        Self::lower_body(block, source, allow_round, helpers, true)
    }

    fn lower_body(
        block: Node<'_>,
        source: &'a str,
        allow_round: bool,
        helpers: HashMap<String, Rc<Self>>,
        strict: bool,
    ) -> Option<Self> {
        let proc = block.parent()?;
        if block.kind() != "begin_end_block"
            || proc.kind() != "procedure_declaration"
            || proc.byte_range().len() > 16_384
            || proc.end_byte() > source.len()
            || proc.has_error()
            || !al_syntax::walk_tree_until(proc, &mut |n| {
                !n.is_extra() && (strict || n.kind() != "case_statement")
            })
        {
            return None;
        }
        let result = &source[proc.child_by_field_name("return_type")?.byte_range()];
        let params = children(proc.child_by_field_name("parameters")?);
        let predicate = strict && result.eq_ignore_ascii_case("Boolean");
        // Predicates have numeric input cells only. declare checks every
        // parameter against the first one's type, including unused inputs.
        let cell_type = if predicate {
            let first = params.iter().find(|n| n.kind() == "parameter")?;
            &source[first.child_by_field_name("type")?.byte_range()]
        } else {
            result
        };
        let number = [Number::Integer, Number::Decimal]
            .into_iter()
            .find(|ty| cell_type.eq_ignore_ascii_case(ty.name()))?;
        let mut p = Self {
            source,
            number,
            predicate,
            implicit_result: (strict && !predicate).then_some((Push, 0)),
            data: Vec::new(),
            parameters: 0,
            frame_slots: 0,
            inlined_instructions: 0,
            helpers,
            slots: Vec::new(),
            code: Vec::new(),
        };
        for param in params {
            if param.kind() == "parameter" {
                p.declare(param)?;
            }
        }
        p.parameters = p.slots.len();
        let mut allow_round = allow_round;
        if let Some(name) = proc.child_by_field_name("return_var") {
            if !strict || predicate {
                return None;
            }
            // A result is a writable local, never an argument. Inlined calls
            // reset it with the other locals on every visit.
            allow_round &= reference_key(p.text(name))? != "round";
            p.implicit_result = Some((Load, p.add_slot(name)?));
        }
        for section in children(proc) {
            if section.kind() != "var_section" {
                continue;
            }
            if predicate {
                return None;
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
        p.frame_slots = p.slots.len();
        p.statement(block, 0)?;
        // Branch targets at the old end now land on the result load.
        if let Some(load @ (Load, _)) = p.implicit_result {
            p.code.extend([load, (Return, 0)]);
        }
        p.helpers.clear();
        if !strict && p.uses_abs() {
            return None;
        }
        if !allow_round
            && p.code
                .iter()
                .any(|&(op, _)| matches!(op, RoundNearest | RoundDown | RoundUp))
        {
            return None;
        }
        if !p
            .code
            .iter()
            .any(|(op, _)| matches!(op, Return | ReturnTrue | ReturnFalse))
        {
            // Even an empty numeric body needs a nonempty instruction array.
            // Only strict numeric routines have an implicit result.
            p.code.extend([p.implicit_result?, (Return, 0)]);
        }
        (p.code.len() <= MAX_INSTRUCTIONS).then_some(p)
    }

    pub(super) fn uses_abs(&self) -> bool {
        self.code.iter().any(|&(op, _)| op == Abs)
    }

    fn call(&mut self, node: Node<'_>, depth: usize) -> Option<Number> {
        let name = only(node.named_child(0)?)?;
        let suffix = node.named_child(1)?;
        if name.kind() != "name" || suffix.kind() != "call_suffix" {
            return None;
        }
        if self.number == Number::Decimal && self.text(name).eq_ignore_ascii_case("Round") {
            return self.round_call(suffix, depth);
        }
        let key = reference_key(self.text(name))?;
        // Explicitly resolved local helpers keep their own semantics. Never
        // widen an Integer Abs to Decimal (the minimum Integer overflows).
        if self.number == Number::Decimal
            && self.text(name).eq_ignore_ascii_case("Abs")
            && !self.helpers.contains_key(&key)
        {
            let arg = only(only(suffix.child_by_field_name("call")?)?)?;
            if self.expression(&[arg], depth)? != Number::Decimal {
                return None;
            }
            self.code.push((Abs, 0));
            return Some(Number::Decimal);
        }
        let helper = Rc::clone(self.helpers.get(&key)?);
        if helper.predicate || helper.number != self.number {
            return None;
        }
        let args = suffix.child_by_field_name("call")?;
        let mut count = 0;
        if args.named_child_count() != 0 {
            let list = only(args)?;
            let mut cursor = list.walk();
            for arg in list.children_by_field_name("argument", &mut cursor) {
                if count == helper.parameters || self.expression(&[arg], depth)? != self.number {
                    return None;
                }
                count += 1;
            }
        }
        if count != helper.parameters {
            return None;
        }
        self.inline(&helper)?;
        Some(self.number)
    }

    fn inline(&mut self, helper: &Self) -> Option<()> {
        let locals = helper.slots.len() - helper.parameters;
        let added = helper.parameters + 2 * locals + helper.code.len() + 1;
        if self.code.len() + added > MAX_INSTRUCTIONS
            || self.frame_slots + helper.frame_slots > MAX_SLOTS
        {
            return None;
        }
        self.frame_slots += helper.frame_slots;
        self.inlined_instructions += added;
        // Append a private frame after existing literals. Earlier load addresses
        // stay valid. Nested frames and their initialisers move by the same offset.
        let base = (self.slots.len() + self.data.len()) as i32;
        self.data
            .resize(self.data.len() + helper.slots.len(), "0".into());
        self.data.extend_from_slice(&helper.data);
        // Arguments are already on the stack in source order. Pop in reverse,
        // then initialise locals on every visit (including a caller loop).
        for i in (1..=helper.parameters).rev() {
            self.code.push((Store, base + i as i32));
        }
        for i in helper.parameters + 1..=helper.slots.len() {
            self.code.extend([(Push, 0), (Store, base + i as i32)]);
        }
        let start = self.code.len() as i32;
        let join = start + helper.code.len() as i32 + 2;
        for &(op, arg) in &helper.code {
            self.code.push(match op {
                Load | Store => (op, base + arg),
                Eq | Ne | Lt | Le | Gt | Ge | Jump => (op, start + arg),
                Return => (Jump, join),
                _ => (op, arg),
            });
        }
        // An unnamed numeric return defaults to zero on fallthrough. Explicit
        // exits skip this instruction and leave their value on the stack.
        self.code.push((Push, 0));
        Some(())
    }

    // Only bare System.Round calls with an explicit precision can be
    // represented here. Omitted precision can depend on company setup.
    fn round_call(&mut self, suffix: Node<'_>, depth: usize) -> Option<Number> {
        let list = only(suffix.child_by_field_name("call")?)?;
        let mut cursor = list.walk();
        let mut args = list.children_by_field_name("argument", &mut cursor);
        let amount = args.next()?;
        let precision = args.next()?;
        let op = match args.next().map(|arg| self.text(arg)) {
            None | Some("'='") => RoundNearest,
            Some("'<'") => RoundDown,
            Some("'>'") => RoundUp,
            _ => return None,
        };
        if args.next().is_some() {
            return None;
        }
        self.expression(&[amount], depth)?;
        self.expression(&[precision], depth)?;
        self.code.push((op, 0));
        Some(Number::Decimal)
    }

    // Tree-sitter represents infix operators as a flat sequence. Split at
    // the last weakest operator so subtraction and MOD remain left-associative.
    // Each accepted expression leaves exactly one new value on the stack.
    fn expression(&mut self, parts: &[Node<'_>], depth: usize) -> Option<Number> {
        if depth > MAX_EXPRESSION_DEPTH {
            return None;
        }
        Some(match parts {
            [n] => match n.kind() {
                "unary_expression" if n.named_child_count() == 2 => {
                    let sign = self.text(n.named_child(0)?);
                    let ty = self.expression(&[n.named_child(1)?], depth + 1)?;
                    match sign {
                        "-" => self.code.push((Neg, 0)),
                        "+" => (),
                        _ => return None,
                    }
                    ty
                }
                "postfix_expression" if n.named_child_count() == 2 => self.call(*n, depth + 1)?,
                "unary_expression"
                | "postfix_expression"
                | "primary_expression"
                | "parenthesized_expression" => self.expression(&[only(*n)?], depth + 1)?,
                "expression" => self.expression(&children(*n), depth + 1)?,
                "name" => {
                    self.code.push((Load, self.slot(*n)?));
                    self.number
                }
                "integer" => {
                    self.code.push((Push, self.text(*n).parse::<i32>().ok()?));
                    Number::Integer
                }
                "decimal" if self.number == Number::Decimal => {
                    // AL has native dotted literals. Keep up to 18 digits exactly,
                    // including fractional scale, without floats or locale conversion.
                    let (whole, fraction) = self.text(*n).split_once('.')?;
                    if whole.len() + fraction.len() > 18 {
                        return None;
                    }
                    let value = whole.parse::<u64>().ok()?;
                    let digits = fraction.parse::<u64>().ok()?;
                    self.data
                        .push(format!("{value}.{digits:0width$}", width = fraction.len()));
                    // Literals share the initialisation area with inlined frames.
                    self.code
                        .push((Load, (self.slots.len() + self.data.len()) as i32));
                    Number::Decimal
                }
                _ => return None,
            },
            _ => {
                let mut split = None;
                for i in (1..parts.len()).step_by(2).rev() {
                    let op = match self.text(parts[i]) {
                        "+" => Add,
                        "-" => Sub,
                        "*" => Mul,
                        "/" if self.number == Number::Decimal => DivideDecimal,
                        s if self.number == Number::Integer && s.eq_ignore_ascii_case("mod") => Mod,
                        s if self.number == Number::Integer && s.eq_ignore_ascii_case("div") => Div,
                        _ => return None,
                    };
                    if matches!(op, Add | Sub) {
                        split = Some((i, op));
                        break;
                    }
                    split.get_or_insert((i, op));
                }
                let (i, op) = split?;
                let lhs = self.expression(&parts[..i], depth + 1)?;
                let rhs = self.expression(&parts[i + 1..], depth + 1)?;
                // Widening literal leaves is exact. Widening an entire Integer
                // subexpression could silently suppress an overflow in AL.
                if self.number == Number::Decimal
                    && lhs == Number::Integer
                    && rhs == Number::Integer
                {
                    return None;
                }
                self.code.push((op, 0));
                self.number
            }
        })
    }

    fn signed_integer(text: &str) -> Option<i32> {
        let digits = text.strip_prefix(['-', '+']).unwrap_or(text).trim_start();
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let magnitude = digits.parse::<i32>().ok()?;
        Some(if text.starts_with('-') {
            -magnitude
        } else {
            magnitude
        })
    }

    fn integer_case(&mut self, n: Node<'_>, depth: usize) -> Option<()> {
        if self.predicate
            || self.number != Number::Integer
            || self.frame_slots >= MAX_SLOTS
            || !al_syntax::walk_tree_until(n, &mut |part| {
                !matches!(
                    part.kind(),
                    "call_suffix" | "while_statement" | "repeat_statement" | "for_statement"
                )
            })
        {
            return None;
        }
        // Comparisons pop both operands. Keep the selector in a private cell
        // so every label sees the same value, even in a relocated helper.
        self.expression(&[n.child_by_field_name("value")?], 0)?;
        self.frame_slots += 1;
        self.data.push("0".into());
        let selector = (self.slots.len() + self.data.len()) as i32;
        self.code.push((Store, selector));

        let mut seen = HashSet::new();
        let mut joins = Vec::new();
        for arm in children(n)
            .into_iter()
            .filter(|c| c.kind() == "case_branch")
        {
            // The editor grammar permits adjacent arms without a separator.
            if arm.next_named_sibling()?.kind() != "kw_end" && !self.text(arm).ends_with(';') {
                return None;
            }
            let labels = children(arm.child_by_field_name("labels")?);
            let mut hits = Vec::new();
            for label in labels {
                if label.kind() == "comma" {
                    continue;
                }
                if label.kind() != "case_label_expression" || self.code.len() + 3 > MAX_INSTRUCTIONS
                {
                    return None;
                }
                let value = Self::signed_integer(self.text(label))?;
                if !seen.insert(value) {
                    return None;
                }
                self.code.extend([(Load, selector), (Push, value), (Ne, 0)]);
                hits.push(self.code.len() - 1);
            }
            // Ne branches on equality. Only the last comparison needs to
            // branch on a miss, skipping the shared body and its join jump.
            let miss = hits.pop()?;
            let body = self.code.len() as i32 + 1;
            for hit in hits {
                self.code[hit].1 = body;
            }
            self.statement(arm.child_by_field_name("body")?, depth + 1)?;
            joins.push(self.code.len());
            self.code.push((Jump, 0));
            self.code[miss] = (Eq, self.code.len() as i32 + 1);
        }
        if joins.is_empty() {
            return None;
        }
        if children(n).iter().any(|part| part.kind() == "kw_else") {
            self.statement(n.child_by_field_name("else_body")?, depth + 1)?;
        }
        let after = self.code.len() as i32 + 1;
        for join in joins {
            self.code[join].1 = after;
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
        let stop = Self::signed_integer(self.text(field("to")?))?;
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

    // The grammar leaves bracket contents unstructured. Check the original
    // spelling before token spacing can turn separated dots into a range.
    pub(super) fn integer_set(text: &str) -> Option<Vec<(i32, i32)>> {
        let mut intervals = Vec::new();
        for member in text.strip_prefix('[')?.strip_suffix(']')?.split(',') {
            // Every member needs at least a load, push and branch.
            if intervals.len() >= MAX_INSTRUCTIONS / 3 {
                return None;
            }
            let (lo, hi) = member.split_once("..").unwrap_or((member, member));
            let lo = Self::signed_integer(lo.trim())?;
            let hi = Self::signed_integer(hi.trim())?;
            if lo > hi || intervals.iter().any(|&(a, b)| lo <= b && a <= hi) {
                return None;
            }
            intervals.push((lo, hi));
        }
        Some(intervals)
    }

    fn integer_membership(&mut self, lhs: Node<'_>, rhs: Node<'_>, negated: bool) -> Option<Op> {
        let name = only(only(only(lhs)?)?)?;
        let set = only(only(only(rhs)?)?)?;
        if self.number != Number::Integer
            || name.kind() != "name"
            || set.kind() != "bracketed_block"
        {
            return None;
        }
        let slot = self.slot(name)?;
        let mut hits = Vec::new();
        for (lo, hi) in Self::integer_set(self.text(set))? {
            // A bare parameter is immutable. Below the lower bound, skip
            // the upper test. Otherwise branch on a match (not > hi).
            if lo != hi {
                let next = self.code.len() as i32 + 7;
                self.code.extend([(Load, slot), (Push, lo), (Ge, next)]);
            }
            let hit = if lo == hi { Ne } else { Gt };
            self.code.extend([(Load, slot), (Push, hi), (hit, 0)]);
            if self.code.len() >= MAX_INSTRUCTIONS {
                return None;
            }
            hits.push(self.code.len() - 1);
        }
        // The caller appends the false jump, followed by the true path.
        // For NOT, misses skip that jump and hits take it.
        if negated {
            self.code.push((Jump, self.code.len() as i32 + 3));
        }
        let target = self.code.len() as i32 + if negated { 1 } else { 2 };
        for hit in hits {
            self.code[hit].1 = target;
        }
        Some(Jump)
    }

    // Emit every false branch, leaving the true arm at the next instruction.
    // The caller patches the false destinations once it knows the arm length.
    fn predicate_test(&mut self, value: Node<'_>) -> Option<Vec<usize>> {
        let parts = children(value);
        let connector = parts.get(1).map(|op| self.text(*op)).unwrap_or("");
        let is_or = connector.eq_ignore_ascii_case("or");
        if !self.predicate || (!is_or && !connector.eq_ignore_ascii_case("and")) {
            let test = self.comparison(value)?;
            self.code.push((test, 0));
            return Some(vec![self.code.len() - 1]);
        }

        // The grammar flattens infix operators. Require alternating grouped
        // comparisons and identical connectors so precedence is unambiguous.
        let (pairs, [last]) = parts.as_chunks::<2>() else {
            return None;
        };
        if pairs.len() >= MAX_PREDICATES {
            return None;
        }
        let grouped = |operand| {
            let group = only(only(only(operand)?)?)?;
            let inner = only(group)?;
            (group.kind() == "parenthesized_expression"
                && inner.kind() == "expression"
                && inner.named_child_count() == 3)
                .then_some(operand)
        };
        let mut branches = Vec::with_capacity(pairs.len() + 1);
        for &[operand, op] in pairs {
            if !self.text(op).eq_ignore_ascii_case(connector) {
                return None;
            }
            let test = self.comparison(grouped(operand)?)?;
            if is_or {
                // A miss skips the shortcut and evaluates the next test.
                self.code.push((test, self.code.len() as i32 + 3));
                self.code.push((Jump, 0));
            } else {
                self.code.push((test, 0));
            }
            branches.push(self.code.len() - 1);
        }
        let test = self.comparison(grouped(*last)?)?;
        self.code.push((test, 0));
        if is_or {
            self.patch_here(&branches);
            branches.clear();
        }
        branches.push(self.code.len() - 1);
        Some(branches)
    }

    fn patch_here(&mut self, branches: &[usize]) {
        for &branch in branches {
            self.code[branch].1 = self.code.len() as i32 + 1;
        }
    }

    fn comparison(&mut self, mut expr: Node<'_>) -> Option<Op> {
        // Peel only wrappers around a whole predicate. In particular, the
        // NOT in "not A < B" belongs to A and must fail the operand checks.
        let mut negated = false;
        let mut depth = 0;
        while self.predicate && !(expr.kind() == "expression" && expr.named_child_count() == 3) {
            depth += 1;
            if depth > MAX_EXPRESSION_DEPTH {
                return None;
            }
            expr = match expr.kind() {
                "unary_expression" if expr.named_child_count() == 2 => {
                    if only(expr.named_child(0)?)?.kind() != "op_not" {
                        return None;
                    }
                    negated = !negated;
                    expr.named_child(1)?
                }
                "expression"
                | "unary_expression"
                | "postfix_expression"
                | "primary_expression"
                | "parenthesized_expression" => only(expr)?,
                _ => return None,
            };
        }
        let parts = children(expr);
        if let [lhs, op, rhs] = parts.as_slice() {
            if self.predicate && self.text(*op).eq_ignore_ascii_case("in") {
                return self.integer_membership(*lhs, *rhs, negated);
            }
        }
        let (i, test) = parts.iter().enumerate().find_map(|(i, n)| {
            let (op, inverse) = match self.text(*n) {
                "=" => (Eq, Ne),
                "<>" => (Ne, Eq),
                "<" => (Lt, Ge),
                "<=" => (Le, Gt),
                ">" => (Gt, Le),
                ">=" => (Ge, Lt),
                _ => return None,
            };
            Some((i, if negated { inverse } else { op }))
        })?;
        if self.predicate {
            // Require a bare parameter on at least one side. The other may
            // be a single literal with an optional unary sign. The general
            // expression lowerer alone would also admit calls and arithmetic.
            let [lhs, _, rhs] = parts.as_slice() else {
                return None;
            };
            let mut has_parameter = false;
            for operand in [lhs, rhs] {
                let signed = operand.named_child_count() == 2;
                let atom = if signed {
                    operand.named_child(1)?
                } else {
                    *operand
                };
                match only(only(only(atom)?)?)?.kind() {
                    "name" if !signed => has_parameter = true,
                    "integer" | "decimal" => (),
                    _ => return None,
                }
            }
            if !has_parameter {
                return None;
            }
        }
        self.expression(&parts[..i], depth)?;
        self.expression(&parts[i + 1..], depth)?;
        Some(test)
    }

    fn statement(&mut self, n: Node<'_>, depth: usize) -> Option<()> {
        if depth > 48 {
            return None;
        }
        let field = |name: &str| n.child_by_field_name(name);
        match n.kind() {
            "for_statement" | "while_statement" | "repeat_statement"
                if self.predicate || self.number == Number::Decimal =>
            {
                return None
            }
            "case_statement" => self.integer_case(n, depth)?,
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
                    .find(|c| c.kind() == "argument_list");
                let Some(args) = args.filter(|a| a.named_child_count() != 0) else {
                    self.code.extend([self.implicit_result?, (Return, 0)]);
                    return Some(());
                };
                let value = only(only(args)?)?;
                if self.predicate {
                    // Match the entire raw argument. Quoted "True" and "False"
                    // are numeric names, and conditions still require comparisons.
                    let raw = self.text(value);
                    if raw.eq_ignore_ascii_case("true") {
                        self.code.push((ReturnTrue, 0));
                        return Some(());
                    }
                    if raw.eq_ignore_ascii_case("false") {
                        self.code.push((ReturnFalse, 0));
                        return Some(());
                    }
                    let on_false = self.predicate_test(value)?;
                    self.code.push((ReturnTrue, 0));
                    self.patch_here(&on_false);
                    self.code.push((ReturnFalse, 0));
                } else {
                    self.expression(&[value], 0)?;
                    self.code.push((Return, 0));
                }
            }
            "expression_statement" if !self.predicate => {
                let parts = children(only(n)?);
                let compound = match self.text(*parts.get(1)?) {
                    ":=" => None,
                    "+=" => Some(Add),
                    "-=" => Some(Sub),
                    "*=" => Some(Mul),
                    "/=" if self.number == Number::Decimal => Some(DivideDecimal),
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
                let condition = field("condition")?;
                if n.kind() == "if_statement" {
                    let on_false = self.predicate_test(condition)?;
                    self.statement(field("consequence")?, depth + 1)?;
                    if let Some(other) = field("alternative") {
                        let join = self.code.len();
                        self.code.push((Jump, 0));
                        self.patch_here(&on_false);
                        self.statement(other, depth + 1)?;
                        self.code[join].1 = self.code.len() as i32 + 1;
                    } else {
                        self.patch_here(&on_false);
                    }
                } else {
                    let test = self.comparison(condition)?;
                    if n.kind() == "repeat_statement" {
                        self.code.push((test, start as i32 + 1));
                        return Some(());
                    }
                    let branch = self.code.len();
                    self.code.push((test, 0));
                    self.statement(field("body")?, depth + 1)?;
                    self.code.push((Jump, start as i32 + 1));
                    self.code[branch].1 = self.code.len() as i32 + 1;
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
    allow_round: bool,
    allocate: &mut dyn FnMut(Number) -> String,
) -> Option<(String, String)> {
    let program = Program::lower_body(block, source, allow_round, HashMap::new(), false)?;
    emit(&program, pc, allocate)
}

pub(super) fn emit(
    program: &Program<'_>,
    pc: &str,
    allocate: &mut dyn FnMut(Number) -> String,
) -> Option<(String, String)> {
    let mut fresh = || allocate(program.number);
    let (sp, arg, opcode, ops, args, cells) =
        (fresh(), fresh(), fresh(), fresh(), fresh(), fresh());
    let count = program.code.len();
    let base = program.slots.len() + program.data.len();
    let ty = program.number.name();
    // Slots occupy the bottom of the frame. Every statement consumes its
    // operands, including both paths of a branch, so loops have zero net
    // stack effect. Each instruction pushes at most one cell.
    let size = base + count;
    let mut vars = format!(
        "{ops}: array[{count}] of Integer;\n{args}: array[{count}] of Integer;\n\
         {cells}: array[{size}] of {ty};\n{sp}: Integer;\n{arg}: Integer;\n{opcode}: Integer;\n"
    );
    let mut out = String::from("begin\n");
    for (i, name) in program
        .slots
        .iter()
        .copied()
        .chain(program.data.iter().map(String::as_str))
        .enumerate()
    {
        writeln!(out, "    {cells}[{}] := {name};", i + 1).ok()?;
    }
    for (i, &(op, operand)) in program.code.iter().enumerate() {
        writeln!(out, "    {ops}[{}] := {};", i + 1, op as u8).ok()?;
        if operand != 0 {
            writeln!(out, "    {args}[{}] := {operand};", i + 1).ok()?;
        }
    }
    writeln!(out, "    {sp} := {base};\n    {pc} := 1;\n    while {pc} <= {count} do begin\n        {arg} := {args}[{pc}];\n        {opcode} := {ops}[{pc}];\n        {pc} := {pc} + 1;\n        case {opcode} of").ok()?;
    let top = format!("{cells}[{sp}]");
    let scratch = if program.number == Number::Decimal {
        let temp = fresh();
        writeln!(vars, "{temp}: Decimal;").ok()?;
        temp
    } else {
        opcode
    };
    let pop = format!("{scratch} := {top}; {sp} := {sp} - 1;");
    for op in [
        Push,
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
        DivideDecimal,
        RoundNearest,
        RoundDown,
        RoundUp,
        ReturnTrue,
        ReturnFalse,
        Abs,
    ] {
        if !program.code.iter().any(|&(used, _)| used == op) {
            continue;
        }
        let body = match op {
            Push => format!("{sp} := {sp} + 1; {top} := {arg};"),
            Load => format!("{sp} := {sp} + 1; {top} := {cells}[{arg}];"),
            Store => format!("{cells}[{arg}] := {top}; {sp} := {sp} - 1;"),
            Neg => format!("{top} := -{top};"),
            Abs => format!("{top} := Abs({top});"),
            Jump => format!("{pc} := {arg};"),
            Return => format!("exit({top});"),
            ReturnTrue => "exit(true);".into(),
            ReturnFalse => "exit(false);".into(),
            RoundNearest => format!("{pop} {top} := Round({top}, {scratch});"),
            RoundDown => format!("{pop} {top} := Round({top}, {scratch}, '<');"),
            RoundUp => format!("{pop} {top} := Round({top}, {scratch}, '>');"),
            Add | Sub | Mul | Mod | Div | DivideDecimal => {
                let symbol = match op {
                    Add => "+",
                    Sub => "-",
                    Mul => "*",
                    Div => "div",
                    DivideDecimal => "/",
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
    use super::super::rewrite::{compile_unit, ProcedureCounts};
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
    fn strict_results_reset_in_loops_and_exit_only_the_inlined_call() {
        use al_runtime::interpreter::dispatch::{dispatch_call, DispatchCtx, INTERP_STACK_BYTES};
        use al_runtime::{Eval, Value};
        use al_source::file_index::FileIndex;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        std::thread::Builder::new()
            .stack_size(INTERP_STACK_BYTES)
            .spawn(|| {
                let source = "codeunit 50100 Probe {
                    procedure Score(N: Integer) Total: Integer
                    var I: Integer;
                    begin
                        I := 0;
                        while I < N do begin
                            I += 1;
                            Total += Part(I);
                        end;
                    end;
                    local procedure Part(X: Integer) Amount: Integer
                    begin
                        if X = 2 then exit;
                        Amount += 4;
                        if X = 1 then exit;
                        if X = 3 then exit(9);
                    end;
                }";
                let mut counts = ProcedureCounts::default();
                let strict = compile_unit(source, &mut counts, true).unwrap();
                assert_eq!((counts.bytecode, counts.typed), (2, 0));
                let mut counts = ProcedureCounts::default();
                let mixed = compile_unit(source, &mut counts, false).unwrap();
                assert_eq!((counts.bytecode, counts.typed), (0, 2));
                for unit in [source, &strict, &mixed] {
                    let index = Arc::new(FileIndex::new());
                    index.add_file("Probe.al".into(), unit.to_owned());
                    let mut ctx = DispatchCtx::new_pure(index);
                    ctx.deadline = Some(Instant::now() + Duration::from_secs(5));
                    for (n, expected) in [(0, 0), (1, 4), (2, 4), (3, 13), (4, 17)] {
                        let args = vec![Value::Integer(n)];
                        match dispatch_call(Some("Probe"), "Score", args, &mut ctx) {
                            Eval::Normal(Value::Integer(v)) | Eval::Exit(Value::Integer(v)) => {
                                assert_eq!(v, expected, "{unit} at {n}");
                            }
                            other => panic!("Unexpected result {other:?} in {unit}"),
                        }
                    }
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn strict_results_execute_empty_exits_and_unset_returns() {
        use al_runtime::interpreter::dispatch::{dispatch_call, DispatchCtx, INTERP_STACK_BYTES};
        use al_runtime::{Eval, Value};
        use al_source::file_index::FileIndex;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        std::thread::Builder::new()
            .stack_size(INTERP_STACK_BYTES)
            .spawn(|| {
                let source = "codeunit 50100 Probe {
                    procedure Assigned() R: Integer begin R := 7; exit(); R := 9; end;
                    procedure Unset(): Integer begin end;
                    procedure Unnamed(): Integer begin exit(); exit(9); end;
                    procedure ViaHelper(): Integer begin exit(3 + Zero()); end;
                    local procedure Zero(): Integer begin end;
                }";
                // Check the generated programs against independent values.
                // Neither oracle depends on interpreting the source exit().
                for strict in [true, false] {
                    let mut counts = ProcedureCounts::default();
                    let generated = compile_unit(source, &mut counts, strict).unwrap();
                    assert_eq!(
                        (counts.bytecode, counts.typed),
                        if strict { (5, 0) } else { (0, 5) }
                    );
                    let index = Arc::new(FileIndex::new());
                    index.add_file("Probe.al".into(), generated);
                    let mut ctx = DispatchCtx::new_pure(index);
                    ctx.deadline = Some(Instant::now() + Duration::from_secs(5));
                    for (name, expected) in [
                        ("Assigned", 7),
                        ("Unset", 0),
                        ("Unnamed", 0),
                        ("ViaHelper", 3),
                    ] {
                        match dispatch_call(Some("Probe"), name, vec![], &mut ctx) {
                            Eval::Normal(Value::Integer(v)) | Eval::Exit(Value::Integer(v)) => {
                                assert_eq!(v, expected, "{name} strict={strict}");
                            }
                            other => {
                                panic!("Unexpected result {other:?} for {name} strict={strict}")
                            }
                        }
                    }
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn strict_results_share_numeric_cells_and_preserve_decimal_scale() {
        check(
            r#"procedure F(A: Decimal) "Net Total": Decimal begin
                "net total" := A;
                if A < 0 then exit();
                "Net Total" += 0.0100;
            end;"#,
            |block, source| {
                let p = Program::build(block, source).unwrap();
                assert_eq!(p.data, ["0.0100"]);
                assert_eq!(
                    p.code,
                    [
                        (Load, 1),
                        (Store, 2),
                        (Load, 1),
                        (Push, 0),
                        (Lt, 8),
                        (Load, 2),
                        (Return, 0),
                        (Load, 2),
                        (Load, 3),
                        (Add, 0),
                        (Store, 2),
                        (Load, 2),
                        (Return, 0),
                    ]
                );
            },
        );
        check(
            "procedure F(): Integer begin exit; end;",
            |block, source| {
                let p = Program::build(block, source).unwrap();
                assert_eq!(p.code, [(Push, 0), (Return, 0)]);
                assert!(compile(block, source, "PcNo", true, &mut |_| panic!()).is_none());
            },
        );
    }

    #[test]
    fn strict_results_reject_ambiguous_bindings_and_unsafe_values() {
        for proc in [
            "procedure F(A: Integer) a: Integer begin exit; end;",
            r#"procedure F() R: Integer var "r": Integer; begin R := 1; end;"#,
            "procedure F(A: Integer) R: Boolean begin exit(A = 1); end;",
            "procedure F(A: Integer): Boolean begin exit; end;",
            "procedure F() R: Text begin exit; end;",
            "procedure F() R: Integer begin R := 1.5; end;",
            "procedure F() R: Integer begin R := 2147483648; end;",
            "procedure F() R: Decimal begin R := 2147483647 + 1; end;",
            "procedure F() R: Integer begin exit(1, 2); end;",
            "procedure F(A: Decimal) Round: Decimal begin exit(Round(A, 0.1)); end;",
            "procedure F(A: Decimal) Abs: Decimal begin exit(Magnitude(A)); end;
             local procedure Magnitude(A: Decimal): Decimal begin exit(Abs(A)); end;",
        ] {
            let unit = format!("codeunit 50100 Probe {{ {proc} }}");
            assert!(
                compile_unit(&unit, &mut ProcedureCounts::default(), true).is_err(),
                "{proc}"
            );
        }
        for count in [MAX_SLOTS - 1, MAX_SLOTS] {
            let vars = (0..count)
                .map(|i| format!("V{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let proc = format!(
                "procedure F() R: Integer var {vars}: Integer; begin R := 2147483647; end;"
            );
            check(&proc, |block, source| {
                assert_eq!(Program::build(block, source).is_some(), count < MAX_SLOTS);
            });
        }
    }

    #[test]
    fn strict_case_samples_selector_once_and_keeps_default_mode_typed() {
        for (labels, fallback) in [("2, 3", "else exit(0);"), ("2", "else exit(0);"), ("2", "")] {
            let proc = format!(
                "procedure Rate(Tier: Integer; Units: Integer): Integer begin
                case Tier of 1: exit(Units); {labels}: exit(Units * 2); {fallback} end;
            end;"
            );
            check(&proc, |block, source| {
                let p = Program::build(block, source).unwrap();
                assert_eq!(p.code.iter().filter(|&&op| op == (Load, 1)).count(), 1);
                assert_eq!(p.frame_slots, 3);
                assert!(Program::lower_body(block, source, true, HashMap::new(), false).is_none());
                let mut counts = ProcedureCounts::default();
                compile_unit(source, &mut counts, true).unwrap();
                assert_eq!((counts.bytecode, counts.typed), (1, 0));
            });
        }
    }

    #[test]
    fn strict_case_rejects_ambiguous_unsafe_and_oversized_inputs() {
        let reject = |body: &str, ty: &str| {
            let unit = format!(
                "codeunit 50101 Probe {{
                procedure Rate(Tier: {ty}): {ty} begin {body} exit(Tier); end;
            }}"
            );
            assert!(
                compile_unit(&unit, &mut ProcedureCounts::default(), true).is_err(),
                "{unit}"
            );
        };
        for arms in [
            "1, 1: exit(1);",
            "0: exit(1); -0: exit(2);",
            "1: exit(1) 2: exit(2);",
            "1: ;",
            "1: exit(1); else",
            "1..3: exit(1);",
            "1 + 1: exit(1);",
            "Tier: exit(1);",
            "-(1): exit(1);",
            "2147483648: exit(1);",
            "-2147483648: exit(1);",
            "1: exit(1); 2: Error('unsafe');",
            "1: while Tier > 0 do Tier := Tier + 1;",
            "1: exit(1); else exit(Unknown);",
            "",
        ] {
            reject(&format!("case Tier of {arms} end;"), "Integer");
        }
        reject("case Tier of 1: exit(Tier); end;", "Decimal");
        reject("case NextTier() of 1: exit(1); end;", "Integer");
        let labels = (0..171)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        reject(&format!("case Tier of {labels}: exit(1); end;"), "Integer");
        reject(
            &"case Tier of 1: exit(1); end; ".repeat(MAX_SLOTS),
            "Integer",
        );
    }

    #[test]
    fn strict_predicates_match_source_and_boundary_oracles() {
        use al_runtime::interpreter::dispatch::{dispatch_call, DispatchCtx, INTERP_STACK_BYTES};
        use al_runtime::{Eval, Value};
        use al_source::file_index::FileIndex;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        std::thread::Builder::new()
            .stack_size(INTERP_STACK_BYTES)
            .spawn(|| {
                let verify_modes = |ty: &str, inputs: [&str; 3], body: &str, expected: [bool; 3], strict_only: bool| {
                    let source = format!("codeunit 50100 Probe {{
                        procedure Eligible(Quantity: {ty}; Minimum: {ty}): Boolean
                        begin {body}; end;
                    }}");
                    let mut counts = ProcedureCounts::default();
                    let generated = compile_unit(&source, &mut counts, true).unwrap();
                    assert_eq!((counts.bytecode, counts.typed), (1, 0));
                    let mut mixed_counts = ProcedureCounts::default();
                    let mixed = compile_unit(&source, &mut mixed_counts, false);
                    let mut units = vec![source, generated];
                    if strict_only {
                        assert!(mixed.is_err());
                    } else {
                        units.push(mixed.unwrap());
                        assert_eq!((mixed_counts.bytecode, mixed_counts.typed), (0, 1));
                    }
                    let value = |s: &str| match ty {
                        "Integer" => Value::Integer(s.parse().unwrap()),
                        _ => Value::Decimal(s.parse().unwrap()),
                    };
                    for unit in &units {
                        let index = Arc::new(FileIndex::new());
                        index.add_file("Probe.al".into(), unit.to_owned());
                        let mut ctx = DispatchCtx::new_pure(index);
                        ctx.deadline = Some(Instant::now() + Duration::from_secs(5));
                        for (input, want) in inputs.into_iter().zip(expected) {
                            let args = vec![value(input), value(inputs[1])];
                            match dispatch_call(Some("Probe"), "Eligible", args, &mut ctx) {
                                Eval::Normal(Value::Boolean(v)) | Eval::Exit(Value::Boolean(v)) =>
                                    assert_eq!(v, want, "{body} at {input} in {unit}"),
                                other => panic!("Unexpected result {other:?} in {unit}"),
                            }
                        }
                    }
                };
                let verify = |ty, inputs, body, expected| verify_modes(ty, inputs, body, expected, false);
                // Expectations in order of Quantity below, at and above Minimum.
                for (body, expected) in [
                    ("exit(Quantity >= Minimum)", [false, true, true]),
                    ("exit(Minimum > Quantity)", [true, false, false]),
                    ("exit(Quantity = Minimum)", [false, true, false]),
                    ("exit(Quantity <> Minimum)", [true, false, true]),
                    ("exit(Quantity < Minimum)", [true, false, false]),
                    ("exit(Quantity <= Minimum)", [true, true, false]),
                    ("exit(not (Quantity < Minimum))", [false, true, true]),
                    ("exit(NOT ((Quantity <= Minimum)))", [false, false, true]),
                    ("exit(not (Quantity > Minimum))", [true, true, false]),
                    ("exit(not (Quantity >= Minimum))", [true, false, false]),
                    ("exit(not (Quantity = Minimum))", [true, false, true]),
                    ("exit(not (Quantity <> Minimum))", [false, true, false]),
                    ("exit(not not (Quantity < Minimum))", [true, false, false]),
                    ("exit(((Quantity = Minimum)))", [false, true, false]),
                    ("if not (Quantity < Minimum) then exit(Quantity <> Minimum)", [false, false, true]),
                    ("if Quantity >= Minimum then exit(Minimum < Quantity)", [false, false, true]),
                    ("if Quantity < Minimum then exit(Quantity <> Minimum); exit(Minimum = Quantity)", [true, true, false]),
                    ("if Quantity >= Minimum then begin if Quantity > Minimum then exit(Minimum = Quantity) else exit(Quantity = Minimum); end", [false, true, false]),
                ] {
                    for (ty, inputs) in [
                        ("Integer", ["-2147483647", "0", "2147483647"]),
                        ("Decimal", ["-0.0011", "-0.0010", "-0.0009"]),
                    ] {
                        verify(ty, inputs, body, expected);
                    }
                }
                let membership = |inputs, body: &str, expected| verify_modes("Integer", inputs, body, expected, true);
                // Both truth tables, including the zero and stock boundaries.
                let stock = "exit((Quantity > 0) AnD (Quantity <= Minimum))";
                verify("Integer", ["0", "1", "2"], stock, [false, true, false]);
                verify("Integer", ["0", "-1", "1"], stock, [false, false, false]);
                verify("Decimal", ["0.001", "0.002", "0.003"], stock, [true, true, false]);
                let allowed = "exit((Quantity in [1,3..5]) OR (Quantity = Minimum))";
                membership(["1", "2", "3"], allowed, [true, true, true]);
                membership(["2", "5", "6"], allowed, [false, true, false]);
                membership(["-2147483647", "0", "2147483647"],
                    "exit((Quantity < Minimum) or (Quantity in [2147483647]))", [true, false, true]);
                membership(["1", "2", "3"],
                    "exit((Quantity in [1..2]) and (Quantity in [2..3]))", [false, true, false]);
                let guard = "if (Quantity <= 0) oR (Quantity > Minimum) then exit(false); exit(true)";
                verify("Integer", ["0", "1", "2"], guard, [false, true, false]);
                verify("Integer", ["0", "-1", "1"], guard, [false, false, false]);
                verify("Decimal", ["0.001", "0.002", "0.003"], guard, [true, true, false]);
                let allowed_guard = "if (Quantity in [1,3..5]) AnD (Minimum > 0) then exit(true) else exit(false)";
                membership(["1", "2", "3"], allowed_guard, [true, false, true]);
                membership(["4", "5", "6"], allowed_guard, [true, true, false]);
                membership(["1", "0", "5"], allowed_guard, [false, false, false]);
                // Move the only term that can fail an AND or satisfy an OR
                // through every position, testing both sides of the set gap.
                for len in 3..=8 {
                    for position in 0..len {
                        for (op, neutral) in [("and", "(Quantity >= 0)"), ("or", "(Quantity < 0)")] {
                            let expected = [true, false, true];
                            let mut terms = vec![neutral; len];
                            terms[position] = "(Quantity in [1,3..5])";
                            let condition = terms.join(&format!(" {op} "));
                            membership(["1", "2", "3"], &format!("exit({condition})"), expected);
                            membership(["1", "2", "3"],
                                &format!("if {condition} then exit(true) else exit(false)"), expected);
                        }
                    }
                }
                let decimals = ["-0.011", "-0.010", "-0.009"];
                verify("Decimal", decimals,
                    "exit((Quantity >= -0.010) AnD (Quantity <= Minimum) and (Minimum < 0))",
                    [false, true, false]);
                verify("Decimal", decimals,
                    "if (Quantity < Minimum) OR (Quantity > -0.010) or (Minimum = 0) then exit(false); exit(true)",
                    [false, true, false]);
                let order = "exit(Quantity in [2..5, 10])";
                membership(["1", "2", "3"], order, [false, true, true]);
                membership(["4", "5", "6"], order, [true, true, false]);
                membership(["9", "10", "11"], order, [false, true, false]);
                membership(["1", "2", "6"],
                    "if not (Quantity IN [2..5, 10]) then exit(false); exit(true)", [false, true, false]);
                membership(["1", "2", "6"], "if Quantity in [2..5] then exit(true)", [false, true, false]);
                membership(["-4", "-3", "0"],
                    "if Quantity in [0, -3 .. -1] then exit(true) else exit(false)", [false, true, true]);
                membership(["-2147483647", "0", "2147483647"],
                    "exit(Quantity in [-2147483647, 2147483647])", [true, false, true]);
                let integers = ["-2147483647", "0", "2147483647"];
                verify("Integer", integers, "if Quantity <= 0 then exit(false); exit(true)", [false, false, true]);
                verify("Decimal", ["-1", "0", "1"], "if Quantity < 0 then exit(FaLsE); exit(Quantity >= Minimum)", [false, true, true]);
                verify("Integer", integers, "if Quantity > Minimum then exit(TrUe) else exit(Quantity = Minimum)", [false, true, true]);
                verify("Integer", integers, "exit(Quantity > 0)", [false, false, true]);
                verify("Integer", integers, "exit(-2147483647 = Quantity)", [true, false, false]);
                verify("Integer", integers, "exit(Quantity < +2147483647)", [true, true, false]);
                verify("Decimal", ["-0.01", "0.00", "0.01"], "exit(0 <= Quantity)", [false, true, true]);
                let decimals = ["-0.011", "-0.010", "-0.009"];
                verify("Decimal", decimals, "exit(not (not (Quantity >= -0.010)))", [false, true, true]);
                verify("Decimal", decimals, "exit(-0.010 >= Quantity)", [true, true, false]);
                verify("Decimal", decimals, "if Quantity < -0.01 then exit(Quantity <> 0)", [true, false, false]);
                verify("Decimal", ["0", "0.00000000000000001", "0.00000000000000002"],
                    "exit(+0.00000000000000001 <= Quantity)", [false, true, true]);
                verify("Decimal", ["-99999999999999999.9", "-99999999999999999.8", "0"],
                    "exit(Quantity = -99999999999999999.9)", [true, false, false]);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn strict_predicates_preserve_threshold_scale_and_default_mode() {
        check(
            "procedure Eligible(Balance: Decimal): Boolean begin
                if Balance < -0.01000000000000000 then exit(0 >= Balance);
            end;",
            |block, source| {
                let p = Program::build(block, source).unwrap();
                assert_eq!(p.data, ["0.01000000000000000"]);
                assert_eq!(
                    p.code,
                    [
                        (Load, 1),
                        (Load, 2),
                        (Neg, 0),
                        (Lt, 10),
                        (Push, 0),
                        (Load, 1),
                        (Ge, 9),
                        (ReturnTrue, 0),
                        (ReturnFalse, 0),
                    ]
                );
                let mut counts = ProcedureCounts::default();
                compile_unit(source, &mut counts, false).unwrap();
                assert_eq!((counts.bytecode, counts.typed), (0, 1));
            },
        );
    }

    #[test]
    fn strict_predicates_reject_unsafe_thresholds() {
        for (ty, expr) in [
            ("Integer", "A < 0.0"),
            ("Integer", "-2147483648 <= A"),
            ("Integer", "A > 2147483648"),
            ("Decimal", "A = 2147483648"),
            ("Decimal", "A < -0.010000000000000000"),
            ("Decimal", "0 < 1"),
            ("Decimal", "A < -A"),
            ("Decimal", "A < -(-1)"),
            ("Decimal", "A < - -1"),
            ("Decimal", "A < 0 + 1"),
            ("Decimal", "Abs(A) > 0"),
            ("Decimal", "A > 0 = A"),
            ("Decimal", "A = true"),
        ] {
            let source = format!(
                "codeunit 50100 Probe {{
                    procedure Eligible(A: {ty}): Boolean begin exit({expr}); end;
                }}"
            );
            assert!(
                compile_unit(&source, &mut ProcedureCounts::default(), true).is_err(),
                "{source}"
            );
        }
    }

    #[test]
    fn strict_predicates_quoted_parameters_execute_as_numbers() {
        use al_runtime::interpreter::dispatch::{dispatch_call, DispatchCtx, INTERP_STACK_BYTES};
        use al_runtime::{Eval, Value};
        use al_source::file_index::FileIndex;
        use std::sync::Arc;
        std::thread::Builder::new()
            .stack_size(INTERP_STACK_BYTES)
            .spawn(|| {
                let source = r#"codeunit 50100 Probe {
                procedure Eligible("True": Integer; "False": Integer): Boolean
                begin exit("True" = "False"); end;
            }"#;
                let generated =
                    compile_unit(source, &mut ProcedureCounts::default(), true).unwrap();
                for unit in [source, &generated] {
                    let index = Arc::new(FileIndex::new());
                    index.add_file("Probe.al".into(), unit.into());
                    let mut ctx = DispatchCtx::new_pure(index);
                    for (rhs, expected) in [(7, true), (8, false)] {
                        let args = vec![Value::Integer(7), Value::Integer(rhs)];
                        match dispatch_call(Some("Probe"), "Eligible", args, &mut ctx) {
                            Eval::Normal(Value::Boolean(v)) | Eval::Exit(Value::Boolean(v)) => {
                                assert_eq!(
                                    v,
                                    expected,
                                    "input (7, {rhs}), generated = {}",
                                    unit == generated
                                )
                            }
                            other => panic!("Unexpected result {other:?}"),
                        }
                    }
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn strict_predicates_distinguish_boolean_literals_from_quoted_parameters() {
        let compile = |body: &str| {
            let source = format!(
                r#"codeunit 50100 Probe {{
                procedure Eligible("True": Integer; "False": Integer): Boolean
                begin {body}; end;
            }}"#
            );
            compile_unit(&source, &mut ProcedureCounts::default(), true)
        };
        compile(r#"if "True" >= "False" then exit("tRuE" = "FALSE")"#).unwrap();
        compile(r#"if "True" >= "False" then exit(TrUe); exit(false)"#).unwrap();
        for body in [
            r#"exit("True")"#,
            r#"exit("False")"#,
            "exit('true')",
            "exit(true, false)",
            "exit(true())",
            "exit(not false)",
            "exit((true))",
            "if true then exit(false)",
            "exit(true); exit(1 + 1 = 2)",
            "exit(true = false)",
            r#"exit("True" = FaLsE)"#,
            r#"if TrUe = "False" then exit("True" = "False")"#,
            r#"if "True" = false then exit("True" = "False")"#,
        ] {
            assert!(compile(body).is_err(), "accepted {body}");
        }
    }

    #[test]
    fn strict_compound_guards_branch_to_the_correct_arm() {
        check(
            "procedure CanShip(Qty: Integer; Available: Integer): Boolean begin
                if (Qty <= 0) or (Qty > Available) then exit(false); exit(true); end;",
            |block, source| {
                let p = Program::build(block, source).unwrap();
                // An OR hit skips the second comparison to return false.
                assert_eq!(
                    p.code[2..],
                    [
                        (Le, 5),
                        (Jump, 8),
                        (Load, 1),
                        (Load, 2),
                        (Gt, 9),
                        (ReturnFalse, 0),
                        (ReturnTrue, 0),
                    ]
                );
            },
        );
        check(
            "procedure Allowed(Status: Integer; Qty: Integer): Boolean begin
                if (Status in [1,3..5]) and (Qty > 0) then exit(true) else exit(false); end;",
            |block, source| {
                let p = Program::build(block, source).unwrap();
                // Both the set miss and the quantity miss reach the else.
                assert_eq!(
                    p.code[9..],
                    [
                        (Jump, 16),
                        (Load, 2),
                        (Push, 0),
                        (Gt, 16),
                        (ReturnTrue, 0),
                        (Jump, 17),
                        (ReturnFalse, 0),
                    ]
                );
            },
        );
    }

    #[test]
    fn strict_compound_predicates_require_bounded_grouped_total_tests() {
        let accepts = |body: &str| {
            let unit = format!(
                "codeunit 50100 Probe {{
                procedure Eligible(A: Integer; B: Integer): Boolean begin {body}; end;
            }}"
            );
            compile_unit(&unit, &mut ProcedureCounts::default(), true).is_ok()
        };
        for condition in [
            "A > 0 and B > 0",
            "(A > 0) and B > 0",
            "A > 0 or (B > 0)",
            "(A > 0) xor (B > 0)",
            "(A > 0) and (B > 0) or (A = B)",
            "(A > 0) or (B > 0) or (A = B) and (B = 1)",
            "(A > 0) and ((B > 0) and (A = B))",
            "(A > 0) and (B > 0) and ((A = B))",
            "(A > 0) and (B > 0) and A = B",
            "(A > 0) or (B > 0) or (Check(A) = 1)",
            "(A > 0) and (B > 0) and (A := 1)",
            "(A > 0) and (B > 0) and (Unknown = 1)",
            "(A > 0) or (B > 0) or (A div B = 1)",
            "(A > 0) or (B > 0) or (A = 2147483648)",
            "(A > 0) or (B > 0) or (A in [1..2147483648])",
            "(A > 0) and (B > 0) and (A = 1.5)",
            &["(A > 0)"; 9].join(" and "),
            &["(A > 0)"; 9].join(" or "),
            "((A > 0) and (B > 0)) or (A = B)",
            "(A > 0) and (not (B > 0))",
            "(A > 0) or (B div A > 0)",
            "(A + 1 > 0) and (B > 0)",
            "(A > 0) or (Check(B) > 0)",
            "(A > 0) and (Unknown = B)",
            "(A in [5..1]) or (A = B)",
            "(A > 0) or (B in [1,])",
            "(A > 0) or (B = )",
        ] {
            assert!(!accepts(&format!("exit({condition})")), "{condition}");
            assert!(
                !accepts(&format!("if {condition} then exit(true)")),
                "{condition}"
            );
        }
        // Eight membership misses and two returns leave room for 167
        // singletons with AND, or 165 with the seven extra OR shortcuts.
        for (op, limit) in [("and", 167), ("or", 165)] {
            for count in [limit, limit + 1] {
                let list = (0..count - 7)
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                let tail = format!(" {op} (B in [1])").repeat(7);
                assert_eq!(
                    accepts(&format!("exit((A in [{list}]){tail})")),
                    count == limit
                );
            }
        }
        // 169 singletons, two miss jumps, a shortcut and two returns fill
        // all 512 instructions for OR. AND saves one jump.
        let left = (0..85).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
        for (count, fits) in [(84, true), (85, false)] {
            let list = (0..count)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(",");
            for op in ["and", "or"] {
                assert_eq!(
                    accepts(&format!("exit((A in [{left}]) {op} (B in [{list}]))")),
                    fits
                );
            }
        }
    }

    #[test]
    fn strict_membership_counts_each_branch_against_the_instruction_budget() {
        // Three instructions per singleton, plus the miss jump and two returns.
        for (count, fits) in [(169, true), (170, false)] {
            let list = (0..count)
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join(",");
            let unit = format!(
                "codeunit 50100 Probe {{
                procedure Eligible(A: Integer): Boolean begin exit(A in [{list}]); end;
            }}"
            );
            assert_eq!(
                compile_unit(&unit, &mut ProcedureCounts::default(), true).is_ok(),
                fits
            );
        }
    }

    #[test]
    fn strict_membership_rejects_unproven_sets_and_selectors() {
        for condition in [
            "A in []",
            "A in [1,]",
            "A in [1,,2]",
            "A in [1..]",
            "A in [..2]",
            "A in [5..2]",
            "A in [1..3, 3]",
            "A in [1, +1]",
            "A in [1..2..3]",
            "A in [1 . . 2]",
            "A in [1, 2 /* bound */]",
            "A in [1.5]",
            "A in ['1']",
            "A in [B]",
            "A in [1..B]",
            "A in [Abs(B)]",
            "A in [1 + 2]",
            "A in [2147483648]",
            "A in [-2147483648]",
            "A + B in [1]",
            "Abs(A) in [1]",
            "Unknown in [1]",
            "not A in [1]",
            "A in [1] or B in [2]",
            "A in [1][2]",
            "A in [1] = true",
        ] {
            let unit = format!(
                "codeunit 50100 Probe {{
                procedure Eligible(A: Integer; B: Integer): Boolean begin exit({condition}); end;
            }}"
            );
            assert!(
                compile_unit(&unit, &mut ProcedureCounts::default(), true).is_err(),
                "{condition}"
            );
        }
    }

    #[test]
    fn strict_predicates_reject_unsupported_inputs_and_numeric_calls() {
        let predicate =
            "local procedure Eligible(A: Integer; B: Integer): Boolean begin exit(A >= B); end;";
        let mut counts = ProcedureCounts::default();
        compile_unit(
            &format!("codeunit 50100 Probe {{ {predicate} }}"),
            &mut counts,
            false,
        )
        .unwrap();
        assert_eq!((counts.bytecode, counts.typed), (0, 1));

        for proc in [
            predicate.replace("B: Integer", "B: Decimal"),
            predicate.replace("A: Integer", "var A: Integer"),
            predicate.replace("): Boolean", ") Result: Boolean"),
            predicate.replace("Integer", "Decimal").replace("A >= B", "A in [1..2]"),
            predicate.replace("A >= B", "A"),
            predicate.replace("A >= B", "A >= B = A"),
            predicate.replace("A >= B", "A >= Unknown"),
            predicate.replace("A >= B", "A + B >= B"),
            predicate.replace("A >= B", "not A >= B"),
            predicate.replace("A >= B", "not (A + B >= B)"),
            predicate.replace("A >= B", "not (Abs(A) >= B)"),
            predicate.replace("A >= B", "not (A < B) and (A = B)"),
            predicate.replace("A >= B", "not ((A < B) or (A = B))"),
            predicate.replace("A >= B", &format!("{}(A >= B)", "not ".repeat(49))),
            predicate.replace("begin", "begin A := B;"),
            predicate.replace("begin", "begin while A < B do"),
            predicate.replace("begin", "begin if A then"),
            predicate.replace("begin", "begin if (A = B) or (B < 1) then A := B;"),
            predicate.replace("Integer", "Decimal").replace("begin", "begin if (A = B) and (B < 0.000000000000000001) then"),
            predicate.replace("begin", "var C: Integer; begin"),
            predicate.replace("exit(A >= B);", &"exit(A >= B);".repeat(103)),
            format!("{predicate} procedure Score(X: Integer): Integer begin exit(1 + Eligible(X, X)); end;"),
        ] {
            let unit = format!("codeunit 50100 Probe {{ {proc} }}");
            let reason = compile_unit(&unit, &mut ProcedureCounts::default(), true).unwrap_err();
            assert!(reason.contains("inspectable"), "{proc}: {reason}");
        }
    }

    #[test]
    fn decimal_abs_evaluates_the_delta_once() {
        check(
            "procedure Delta(Amount: Decimal; Expected: Decimal): Decimal begin exit(Abs(Amount - Expected)); end;",
            |block, source| {
                let p = Program::build(block, source).unwrap();
                assert_eq!(p.code, [(Load, 1), (Load, 2), (Sub, 0), (Abs, 0), (Return, 0)]);
            },
        );
    }

    #[test]
    fn call_evaluates_even_unused_arguments_once_in_source_order() {
        check(
            "local procedure Twice(A: Integer; Unused: Integer): Integer begin exit(A + A); end;",
            |helper, source| {
                let twice = Rc::new(Program::build(helper, source).unwrap());
                check(
                    "procedure Score(X: Integer): Integer begin exit(7 - Twice(X + 1, 9 div X)); end;",
                    |block, caller| {
                        let helpers = HashMap::from([("twice".to_owned(), twice)]);
                        let p = Program::lower(block, caller, true, helpers).unwrap();
                        assert_eq!(p.code, [
                            (Push, 7),
                            (Load, 1), (Push, 1), (Add, 0),
                            (Push, 9), (Load, 1), (Div, 0),
                            (Store, 3), (Store, 2),
                            (Load, 2), (Load, 2), (Add, 0),
                            (Jump, 15), (Push, 0),
                            (Sub, 0), (Return, 0)
                        ]);
                    },
                );
            },
        );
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
                let (vars, body) = compile(block, source, "PcNo", true, &mut |_| {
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
    fn decimal_pricing_preserves_order_and_uses_integer_addresses() {
        let signature = "procedure Net(Quantity: Decimal; UnitPrice: Decimal; Discount: Decimal): Decimal var Due: Decimal;";
        check(
            &format!(
                "{signature} begin
                Due := Quantity * UnitPrice * (1 - Discount / 100);
                if Due > 0 then Due *= 1.175 else Due := -Due;
                exit(Due);
            end;"
            ),
            |block, source| {
                let p = Program::build(block, source).unwrap();
                assert_eq!(p.data, ["1.175"]);
                assert_eq!(
                    p.code,
                    [
                        (Load, 1),
                        (Load, 2),
                        (Mul, 0),
                        (Push, 1),
                        (Load, 3),
                        (Push, 100),
                        (DivideDecimal, 0),
                        (Sub, 0),
                        (Mul, 0),
                        (Store, 4),
                        (Load, 4),
                        (Push, 0),
                        (Gt, 19),
                        (Load, 4),
                        (Load, 5),
                        (Mul, 0),
                        (Store, 4),
                        (Jump, 22),
                        (Load, 4),
                        (Neg, 0),
                        (Store, 4),
                        (Load, 4),
                        (Return, 0),
                    ]
                );
                let mut i = 0;
                let (vars, body) = compile(block, source, "PcNo", true, &mut |_| {
                    i += 1;
                    format!("Tmp{i}")
                })
                .unwrap();
                assert!(vars.contains("Tmp4: array[23] of Integer;"));
                assert!(vars.contains("Tmp5: array[23] of Integer;"));
                assert!(vars.contains("Tmp6: array[28] of Decimal;"));
                assert!(vars.contains("Tmp7: Decimal;"));
                assert!(body.contains("Tmp6[5] := 1.175;"));
                assert!(body.contains("Tmp1 := 5;"));
                assert!(body.contains("Tmp6[Tmp1] := Tmp6[Tmp1] / Tmp7;"));
                assert!(body.contains("if Tmp6[Tmp1] <= Tmp7 then PcNo := Tmp2;"));
                check(
                    &format!("{signature} PcNo: Integer; {vars} {body};"),
                    |_, _| {},
                );
            },
        );
    }

    #[test]
    fn decimal_constants_preserve_scale_and_cannot_overlap_the_stack() {
        check("procedure F(Price: Decimal): Decimal begin Price /= 0.00010; exit(+Price + 1.00); end;",
            |block, source| {
                let p = Program::build(block, source).unwrap();
                assert_eq!(p.data, ["0.00010", "1.00"]);
                assert_eq!(p.code, [
                    (Load, 1), (Load, 2), (DivideDecimal, 0), (Store, 1),
                    (Load, 1), (Load, 3), (Add, 0), (Return, 0),
                ]);
            });
    }

    #[test]
    fn decimal_declines_unproven_conversions_integer_subexpressions_and_loops() {
        for proc in [
            "procedure F(A: Integer): Decimal begin exit(A); end;",
            "procedure F(A: Decimal): Decimal var B: Integer; begin B := A; exit(B); end;",
            "procedure F(var A: Decimal): Decimal begin exit(A); end;",
            "procedure F(A: Decimal): Decimal begin exit(A * (2147483647 + 1)); end;",
            "procedure F(A: Decimal): Decimal begin exit(A * (1 / 2)); end;",
            "procedure F(A: Decimal): Decimal begin exit(A * 123456789012345678.9); end;",
            "procedure F(A: Decimal): Decimal begin exit(A div 2); end;",
            "procedure F(A: Decimal): Decimal begin exit(A mod 2); end;",
            "procedure F(A: Decimal): Decimal begin while A > 0 do A -= 1; exit(A); end;",
            "procedure F(A: Decimal): Decimal begin repeat A -= 1 until A = 0; exit(A); end;",
            "procedure F(A: Decimal): Decimal begin for A := 1 to 2 do exit(A); end;",
            "procedure F(A: Integer): Integer begin exit(A * 1.175); end;",
        ] {
            check(proc, |block, source| {
                assert!(
                    compile(block, source, "PcNo", true, &mut |_| panic!(
                        "unexpected allocation"
                    ))
                    .is_none(),
                    "{proc}"
                );
            });
        }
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
                let (vars, body) = compile(block, source, "PcNo", true, &mut |_| {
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
                assert!(compile(block, source, "PcNo", true, &mut |_| panic!(
                    "unexpected allocation"
                ))
                .is_none());
            });
        }
    }
}
