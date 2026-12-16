//! `JsonObject`, `JsonArray`, `JsonToken` and `JsonValue`.
//!
//! AL's JSON types are references: `Obj2 := Obj1` shares one object, and a
//! token from `Obj.Get('child', Token)` changes the child inside `Obj`. A
//! JSON value is therefore a [`JsonRef`], a handle that the [`JsonArena`] the
//! dispatch context owns maps to a node. `Obj2 := Obj1` copies the handle,
//! and `Get` makes a new handle to the child's node. `ReadFrom` points the
//! handle at a new node and leaves the old one in the tree that holds it,
//! as BC disconnects the variable from its tree. A declared variable gets
//! its handle when declared, so copies made before its first use still
//! share one; the node, an empty value of the declared type, is made on
//! first use.
//!
//! Text is written compactly (`{"a":1}`), as BC's `WriteTo` does. Numbers
//! keep their exact decimal value. Dates and times are written in the XML
//! format (`2026-09-05`).

use std::collections::{HashMap, HashSet};

use rust_decimal::prelude::*;

use crate::interpreter::dispatch::DispatchCtx;
use crate::interpreter::eval_error;
use crate::interpreter::scope::{Eval, ScopeStack};
use crate::interpreter::value::{self, Value};

/// The declared JSON type of a variable or value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JsonKind {
    Object,
    Array,
    Token,
    Value,
}

impl JsonKind {
    fn name(self) -> &'static str {
        match self {
            JsonKind::Object => "JsonObject",
            JsonKind::Array => "JsonArray",
            JsonKind::Token => "JsonToken",
            JsonKind::Value => "JsonValue",
        }
    }
}

/// How many levels deep `WriteTo`, `Clone` and the copy `Add` makes walk
/// into a JSON value, one native frame per level. `child_for` copies a value
/// added to itself, so the arena holds no cycle. A value nested deeper than
/// this, or a cycle that reached the arena by another route, is an AL error
/// in place of a stack overflow that ends the process.
const MAX_JSON_DEPTH: usize = 10_000;

fn too_deep(operation: &str) -> String {
    format!(
        "{operation} nested more than {MAX_JSON_DEPTH} levels deep is past the local test \
         runtime's limit"
    )
}

/// A JSON variable's value: its type and the handle of the node it refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JsonRef {
    pub kind: JsonKind,
    pub handle: Option<usize>,
}

/// A scalar JSON value.
#[derive(Debug, Clone, PartialEq)]
enum Scalar {
    Null,
    Bool(bool),
    Number(Decimal),
    Text(String),
}

#[derive(Debug, Clone)]
enum Node {
    Object(Vec<(String, usize)>),
    Array(Vec<usize>),
    Scalar(Scalar),
}

/// Every JSON node the running test has made.
#[derive(Debug, Default, Clone)]
pub struct JsonArena {
    nodes: HashMap<usize, Node>,
    /// Whether each node already sits inside an object or array: adding it
    /// elsewhere then adds a copy, as BC does.
    attached: HashSet<usize>,
    /// The node each [`JsonRef`] handle refers to.
    targets: HashMap<usize, usize>,
}

/// The bytes a node takes as [`value::MAX_HELD_BYTES`] counts them: the
/// node, its place in the arena, and its keys, child ids or text.
fn node_bytes(node: &Node) -> usize {
    const ARENA_ENTRY: usize =
        std::mem::size_of::<(usize, Node)>() + 2 * std::mem::size_of::<usize>();
    ARENA_ENTRY.saturating_add(match node {
        Node::Object(entries) => entries
            .iter()
            .map(|(key, _)| std::mem::size_of::<(String, usize)>().saturating_add(key.len()))
            .sum(),
        Node::Array(items) => items.len().saturating_mul(std::mem::size_of::<usize>()),
        Node::Scalar(Scalar::Text(text)) => text.len(),
        Node::Scalar(_) => 0,
    })
}

impl JsonArena {
    /// Add `node` to the arena. Its bytes count toward the test's total until
    /// the test ends, and the operation that adds it checks the total.
    fn push(&mut self, node: Node) -> usize {
        let id = fresh_id();
        value::add_held_bytes(node_bytes(&node));
        self.nodes.insert(id, node);
        id
    }

    /// The node `handle` refers to. A variable's node is created on first
    /// use, as an empty value of its declared kind.
    fn target(&mut self, handle: usize, kind: JsonKind) -> usize {
        if let Some(node) = self.targets.get(&handle) {
            return *node;
        }
        let node = self.push(empty_node(kind));
        self.targets.insert(handle, node);
        node
    }

    /// A new reference of `kind` to `node`.
    fn reference(&mut self, kind: JsonKind, node: usize) -> Value {
        let handle = fresh_id();
        self.targets.insert(handle, node);
        Value::Json(JsonRef {
            kind,
            handle: Some(handle),
        })
    }

    fn set(&mut self, id: usize, node: Node) {
        let bytes = node_bytes(&node);
        let before = self
            .nodes
            .insert(id, node)
            .map_or(0, |old| node_bytes(&old));
        if bytes >= before {
            value::add_held_bytes(bytes - before);
        } else {
            value::release_held_bytes(before - bytes);
        }
    }

    /// A copy of the value `id` and everything it holds.
    fn deep_copy(&mut self, id: usize) -> Result<usize, String> {
        self.deep_copy_at(id, 0)
    }

    fn deep_copy_at(&mut self, id: usize, depth: usize) -> Result<usize, String> {
        if depth > MAX_JSON_DEPTH {
            return Err(too_deep("Copying a JSON value"));
        }
        let node = match self.nodes[&id].clone() {
            Node::Object(entries) => {
                let mut copies = Vec::with_capacity(entries.len());
                for (key, child) in entries {
                    let copy = self.deep_copy_at(child, depth + 1)?;
                    self.attached.insert(copy);
                    copies.push((key, copy));
                }
                Node::Object(copies)
            }
            Node::Array(items) => {
                let mut copies = Vec::with_capacity(items.len());
                for child in items {
                    let copy = self.deep_copy_at(child, depth + 1)?;
                    self.attached.insert(copy);
                    copies.push(copy);
                }
                Node::Array(copies)
            }
            scalar => scalar,
        };
        Ok(self.push(node))
    }

    /// The node to place inside the container `parent` for `value`: the
    /// referenced node itself, a copy of it, or a new scalar.
    ///
    /// A node that already has a parent is copied, as BC does. So is the
    /// container itself or a node that holds it (`JA.Add(JA)`): attaching
    /// either would make a cycle, which `WriteTo` and the next copy would
    /// follow until the stack overflowed.
    fn child_for(&mut self, parent: usize, value: &Value) -> Result<usize, JsonError> {
        let id = match value {
            Value::Json(JsonRef {
                handle: Some(handle),
                kind,
            }) => {
                let node = self.target(*handle, *kind);
                if self.attached.contains(&node) || self.holds(node, parent) {
                    self.deep_copy(node)?
                } else {
                    node
                }
            }
            Value::Json(JsonRef { kind, handle: None }) => self.push(empty_node(*kind)),
            other => self.push(Node::Scalar(scalar_of(other)?)),
        };
        self.attached.insert(id);
        value::check_held_bytes("Adding a value to a JsonObject or JsonArray")?;
        Ok(id)
    }

    /// Whether `node` is `wanted` or holds it at any depth. Each node is
    /// visited once, so the walk ends on a cycle too.
    fn holds(&self, node: usize, wanted: usize) -> bool {
        let mut pending = vec![node];
        let mut seen = HashSet::new();
        while let Some(id) = pending.pop() {
            if id == wanted {
                return true;
            }
            if !seen.insert(id) {
                continue;
            }
            match &self.nodes[&id] {
                Node::Object(entries) => pending.extend(entries.iter().map(|(_, child)| *child)),
                Node::Array(items) => pending.extend(items.iter().copied()),
                Node::Scalar(_) => {}
            }
        }
        false
    }

    fn write(&self, id: usize, out: &mut String, depth: usize) -> Result<(), String> {
        if depth > MAX_JSON_DEPTH {
            return Err(too_deep("Writing a JSON value"));
        }
        match &self.nodes[&id] {
            Node::Object(entries) => {
                out.push('{');
                for (index, (key, child)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    write_string(key, out);
                    out.push(':');
                    self.write(*child, out, depth + 1)?;
                }
                out.push('}');
            }
            Node::Array(items) => {
                out.push('[');
                for (index, child) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    self.write(*child, out, depth + 1)?;
                }
                out.push(']');
            }
            Node::Scalar(Scalar::Null) => out.push_str("null"),
            Node::Scalar(Scalar::Bool(b)) => out.push_str(if *b { "true" } else { "false" }),
            // Server row json.decimal.writeto: a Decimal keeps its scale
            // (`1.50`, `1000000.0`).
            Node::Scalar(Scalar::Number(n)) => out.push_str(&n.to_string()),
            Node::Scalar(Scalar::Text(t)) => write_string(t, out),
        }
        Ok(())
    }

    fn text_of(&self, id: usize) -> Result<String, String> {
        let mut out = String::new();
        self.write(id, &mut out, 0)?;
        Ok(out)
    }

    fn import(&mut self, parsed: &serde_json::Value) -> Result<usize, String> {
        let node = match parsed {
            serde_json::Value::Object(map) => {
                let mut entries = Vec::with_capacity(map.len());
                for (key, value) in map {
                    let child = self.import(value)?;
                    self.attached.insert(child);
                    entries.push((key.clone(), child));
                }
                Node::Object(entries)
            }
            serde_json::Value::Array(items) => {
                let mut children = Vec::with_capacity(items.len());
                for value in items {
                    let child = self.import(value)?;
                    self.attached.insert(child);
                    children.push(child);
                }
                Node::Array(children)
            }
            serde_json::Value::Null => Node::Scalar(Scalar::Null),
            serde_json::Value::Bool(b) => Node::Scalar(Scalar::Bool(*b)),
            serde_json::Value::Number(n) => {
                let text = n.to_string();
                let number = Decimal::from_str(&text)
                    .or_else(|_| Decimal::from_scientific(&text))
                    .map_err(|_| format!("the JSON number {text} is outside the Decimal range"))?;
                Node::Scalar(Scalar::Number(number))
            }
            serde_json::Value::String(s) => Node::Scalar(Scalar::Text(s.clone())),
        };
        Ok(self.push(node))
    }

    /// Every node `path` selects from `from`, in document order.
    fn select(&self, from: usize, path: &str) -> Result<Vec<usize>, JsonError> {
        let steps = parse_path(path).map_err(|error| match error {
            PathError::Invalid(message) => JsonError::Prefixed(message),
            PathError::Unsupported(message) => JsonError::Unsupported(message),
        })?;
        Ok(self.follow(from, &[from], &steps))
    }

    /// The nodes `steps` reach from `start`. `root` is what `$` names in a
    /// filter.
    fn follow(&self, root: usize, start: &[usize], steps: &[PathStep]) -> Vec<usize> {
        let mut current = start.to_vec();
        let mut descend = false;
        for step in steps {
            if matches!(step, PathStep::Descend) {
                descend = true;
                continue;
            }
            let scope = if std::mem::take(&mut descend) {
                let mut all = Vec::new();
                for node in current {
                    self.self_and_descendants(node, &mut all);
                }
                all
            } else {
                current
            };
            current = scope
                .into_iter()
                .flat_map(|node| self.step(root, node, step))
                .collect();
        }
        current
    }

    fn step(&self, root: usize, node: usize, step: &PathStep) -> Vec<usize> {
        match (step, &self.nodes[&node]) {
            (PathStep::Member(key), _) => self.member(node, key).into_iter().collect(),
            (PathStep::Index(at), Node::Array(items)) => {
                items.get(*at).copied().into_iter().collect()
            }
            (PathStep::Wildcard, Node::Array(items)) => items.clone(),
            (PathStep::Wildcard, Node::Object(entries)) => {
                entries.iter().map(|(_, child)| *child).collect()
            }
            (PathStep::Filter(filter), Node::Array(items)) => items
                .iter()
                .copied()
                .filter(|item| self.accepts(root, *item, filter))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// `node` and every node it holds, in document order. The walk uses a
    /// stack of nodes to visit and visits each node once, so a deep value
    /// takes no native stack and a cycle ends the walk.
    fn self_and_descendants(&self, node: usize, out: &mut Vec<usize>) {
        let mut pending = vec![node];
        let mut seen = HashSet::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            out.push(id);
            match &self.nodes[&id] {
                Node::Object(entries) => {
                    pending.extend(entries.iter().rev().map(|(_, child)| *child));
                }
                Node::Array(items) => pending.extend(items.iter().rev().copied()),
                Node::Scalar(_) => {}
            }
        }
    }

    /// Whether array element `item` passes `filter`. A path operand that
    /// selects several nodes passes when any of them does.
    fn accepts(&self, root: usize, item: usize, filter: &PathFilter) -> bool {
        match filter {
            PathFilter::Any(parts) => parts.iter().any(|part| self.accepts(root, item, part)),
            PathFilter::All(parts) => parts.iter().all(|part| self.accepts(root, item, part)),
            PathFilter::Exists(operand) => !self.operand(root, item, operand).is_empty(),
            PathFilter::Compare(left, op, right) => {
                let left = self.operand(root, item, left);
                let right = self.operand(root, item, right);
                left.iter()
                    .any(|left| right.iter().any(|right| compare(left, *op, right)))
            }
        }
    }

    fn operand(&self, root: usize, item: usize, operand: &FilterOperand) -> Vec<Option<Scalar>> {
        match operand {
            FilterOperand::Literal(scalar) => vec![Some(scalar.clone())],
            FilterOperand::Path { from_root, steps } => {
                let start = if *from_root { root } else { item };
                self.follow(root, &[start], steps)
                    .into_iter()
                    .map(|node| match &self.nodes[&node] {
                        Node::Scalar(scalar) => Some(scalar.clone()),
                        _ => None,
                    })
                    .collect()
            }
        }
    }

    fn member(&self, object: usize, key: &str) -> Option<usize> {
        match &self.nodes[&object] {
            Node::Object(entries) => entries
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, child)| *child),
            _ => None,
        }
    }
}

/// One step of a `SelectToken` path.
#[derive(Debug, Clone)]
enum PathStep {
    /// `.name` or `['name']`.
    Member(String),
    /// `[n]`.
    Index(usize),
    /// `.*` or `[*]`: every child.
    Wildcard,
    /// `..`: the next step applies to every descendant as well.
    Descend,
    /// `[?(...)]`: the array elements the filter accepts.
    Filter(Box<PathFilter>),
}

#[derive(Debug, Clone)]
enum PathFilter {
    /// `a || b`.
    Any(Vec<PathFilter>),
    /// `a && b`.
    All(Vec<PathFilter>),
    /// `@.name`: the path selects something.
    Exists(FilterOperand),
    Compare(FilterOperand, CompareOp, FilterOperand),
}

#[derive(Debug, Clone)]
enum FilterOperand {
    /// `@.a.b` from the element, `$.a.b` from the token queried.
    Path {
        from_root: bool,
        steps: Vec<PathStep>,
    },
    Literal(Scalar),
}

#[derive(Debug, Clone, Copy)]
enum CompareOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Why a path does not parse.
enum PathError {
    /// Malformed, as Business Central would also report.
    Invalid(String),
    /// Valid JSONPath the local runtime does not follow: a slice, a union,
    /// a regular expression, a grouped filter.
    Unsupported(String),
}

/// The step of `path` the local runtime does not follow, as an error
/// message, or `None` when it follows all of them (or the path is
/// malformed, which Business Central rejects too). The test router asks
/// this of a literal `SelectToken` path.
pub fn unsupported_path_step(path: &str) -> Option<String> {
    match parse_path(path) {
        Err(PathError::Unsupported(message)) => Some(message),
        _ => None,
    }
}

fn unsupported(what: &str, text: &str, path: &str) -> PathError {
    PathError::Unsupported(format!(
        "the {what} '{text}' in path '{path}' is not supported by the local runtime"
    ))
}

/// Parse a `SelectToken` path: `$.a.b[0]`, `a.b`, `['a b'].c`, `$..c`,
/// `$.items[*].id`, `$.items[?(@.qty > 1 && @.id == 'A')].price`.
fn parse_path(path: &str) -> Result<Vec<PathStep>, PathError> {
    let text = path.trim();
    let rest = text.strip_prefix('$').unwrap_or(text);
    // A relative path starts with a name: `a.b`.
    let relative = !text.starts_with('$') && !rest.is_empty() && !rest.starts_with(['.', '[']);
    let (steps, rest) = parse_steps(rest, path, relative, false)?;
    if !rest.is_empty() {
        return Err(PathError::Invalid(format!(
            "unexpected '{rest}' in path '{path}'"
        )));
    }
    Ok(steps)
}

/// Read steps from the start of `rest` until one does not start there.
/// `leading_name` reads a bare name first. In a filter a name also ends at
/// white space and at an operator.
fn parse_steps<'t>(
    mut rest: &'t str,
    path: &str,
    leading_name: bool,
    in_filter: bool,
) -> Result<(Vec<PathStep>, &'t str), PathError> {
    let name_end = |text: &str| {
        text.find(|c: char| {
            c == '.' || c == '[' || (in_filter && (c.is_whitespace() || "=!<>&|)".contains(c)))
        })
        .unwrap_or(text.len())
    };
    let mut steps = Vec::new();
    if leading_name {
        let end = name_end(rest);
        steps.push(PathStep::Member(rest[..end].to_string()));
        rest = &rest[end..];
    }
    loop {
        if let Some(after) = rest.strip_prefix("..") {
            steps.push(PathStep::Descend);
            if after.starts_with('[') {
                rest = after;
                continue;
            }
            let (step, after) = dotted_step(after, path, name_end)?;
            steps.push(step);
            rest = after;
        } else if let Some(after) = rest.strip_prefix('.') {
            let (step, after) = dotted_step(after, path, name_end)?;
            steps.push(step);
            rest = after;
        } else if rest.starts_with('[') {
            let (step, after) = bracket_step(rest, path)?;
            steps.push(step);
            rest = after;
        } else {
            return Ok((steps, rest));
        }
    }
}

/// The step after a `.`: `*` or a name.
fn dotted_step<'t>(
    text: &'t str,
    path: &str,
    name_end: impl Fn(&str) -> usize,
) -> Result<(PathStep, &'t str), PathError> {
    if let Some(after) = text.strip_prefix('*') {
        return Ok((PathStep::Wildcard, after));
    }
    let end = name_end(text);
    if end == 0 {
        return Err(PathError::Invalid(format!(
            "a name is missing after '.' in path '{path}'"
        )));
    }
    Ok((PathStep::Member(text[..end].to_string()), &text[end..]))
}

/// The step `[...]` at the start of `text`.
fn bracket_step<'t>(text: &'t str, path: &str) -> Result<(PathStep, &'t str), PathError> {
    let inner = &text[1..];
    if let Some(after) = inner.strip_prefix("?(") {
        let close = filter_end(after)
            .ok_or_else(|| PathError::Invalid(format!("unclosed filter in path '{path}'")))?;
        let expression = &after[..close];
        let filter = parse_filter(expression, path)?;
        return Ok((PathStep::Filter(Box::new(filter)), &after[close + 2..]));
    }
    if let Some(after) = inner.strip_prefix('\'') {
        let close = after
            .find('\'')
            .ok_or_else(|| PathError::Invalid(format!("unclosed quote in path '{path}'")))?;
        let key = &after[..close];
        let after = after[close + 1..].trim_start();
        return match after.strip_prefix(']') {
            Some(rest) => Ok((PathStep::Member(key.to_string()), rest)),
            None => {
                let end = text.find(']').map_or(text.len(), |at| at + 1);
                Err(unsupported("step", &text[..end], path))
            }
        };
    }
    let close = inner
        .find(']')
        .ok_or_else(|| PathError::Invalid(format!("unclosed '[' in path '{path}'")))?;
    let step = &text[..close + 2];
    let inside = inner[..close].trim();
    let rest = &inner[close + 1..];
    if inside == "*" {
        return Ok((PathStep::Wildcard, rest));
    }
    if !inside.is_empty() && inside.chars().all(|c| c.is_ascii_digit()) {
        return inside
            .parse()
            .map(|index| (PathStep::Index(index), rest))
            .map_err(|_| {
                PathError::Invalid(format!("index {inside} is too large in path '{path}'"))
            });
    }
    Err(unsupported("step", step, path))
}

/// Where the filter that starts at `text` (after `[?(`) ends: the `)` that
/// closes it, followed by `]`.
fn filter_end(text: &str) -> Option<usize> {
    let mut depth = 1usize;
    let mut quoted = false;
    for (at, c) in text.char_indices() {
        match c {
            '\'' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => {
                depth -= 1;
                if depth == 0 {
                    return text[at + 1..].starts_with(']').then_some(at);
                }
            }
            _ => {}
        }
    }
    None
}

/// Parse the expression inside `[?(...)]`: comparisons and paths joined by
/// `&&` and `||`.
fn parse_filter(expression: &str, path: &str) -> Result<PathFilter, PathError> {
    let refuse = || unsupported("filter", expression, path);
    let mut any = Vec::new();
    let mut all = Vec::new();
    let mut rest = expression;
    loop {
        rest = rest.trim_start();
        if rest.starts_with(['(', '!']) {
            return Err(refuse());
        }
        let (left, after) = parse_operand(rest, path).ok_or_else(refuse)?;
        rest = after.trim_start();
        let op = [
            ("==", CompareOp::Eq),
            ("!=", CompareOp::Ne),
            ("<=", CompareOp::Le),
            (">=", CompareOp::Ge),
            ("<", CompareOp::Lt),
            (">", CompareOp::Gt),
        ]
        .into_iter()
        .find(|(token, _)| rest.starts_with(token));
        let part = match op {
            Some((token, op)) => {
                let (right, after) =
                    parse_operand(rest[token.len()..].trim_start(), path).ok_or_else(refuse)?;
                rest = after.trim_start();
                PathFilter::Compare(left, op, right)
            }
            None if matches!(left, FilterOperand::Path { .. }) => PathFilter::Exists(left),
            None => return Err(refuse()),
        };
        all.push(part);
        if let Some(after) = rest.strip_prefix("&&") {
            rest = after;
        } else if let Some(after) = rest.strip_prefix("||") {
            any.push(joined(std::mem::take(&mut all), PathFilter::All));
            rest = after;
        } else if rest.is_empty() {
            any.push(joined(all, PathFilter::All));
            return Ok(joined(any, PathFilter::Any));
        } else {
            return Err(refuse());
        }
    }
}

fn joined(mut parts: Vec<PathFilter>, join: fn(Vec<PathFilter>) -> PathFilter) -> PathFilter {
    if parts.len() == 1 {
        parts.remove(0)
    } else {
        join(parts)
    }
}

/// One side of a filter comparison: `@.path`, `$.path`, `'text'`, a
/// number, `true`, `false` or `null`. `None` for anything else.
fn parse_operand<'t>(text: &'t str, path: &str) -> Option<(FilterOperand, &'t str)> {
    let path_from = |rest: &'t str, from_root: bool| {
        let (steps, rest) = parse_steps(rest, path, false, true).ok()?;
        Some((FilterOperand::Path { from_root, steps }, rest))
    };
    if let Some(rest) = text.strip_prefix('@') {
        return path_from(rest, false);
    }
    if let Some(rest) = text.strip_prefix('$') {
        return path_from(rest, true);
    }
    if let Some(rest) = text.strip_prefix('\'') {
        let close = rest.find('\'')?;
        let literal = Scalar::Text(rest[..close].to_string());
        return Some((FilterOperand::Literal(literal), &rest[close + 1..]));
    }
    for (word, scalar) in [
        ("true", Scalar::Bool(true)),
        ("false", Scalar::Bool(false)),
        ("null", Scalar::Null),
    ] {
        if let Some(rest) = text.strip_prefix(word) {
            return Some((FilterOperand::Literal(scalar), rest));
        }
    }
    let end = text
        .find(|c: char| !(c.is_ascii_digit() || "+-.eE".contains(c)))
        .unwrap_or(text.len());
    let number = &text[..end];
    let value = Decimal::from_str(number)
        .or_else(|_| Decimal::from_scientific(number))
        .ok()?;
    Some((FilterOperand::Literal(Scalar::Number(value)), &text[end..]))
}

/// A filter comparison of two values. Numbers compare by value and text
/// ordinally. Values of different types are unequal and unordered, and an
/// object or array (`None`) equals nothing.
fn compare(left: &Option<Scalar>, op: CompareOp, right: &Option<Scalar>) -> bool {
    use std::cmp::Ordering;
    let order = match (left, right) {
        (Some(Scalar::Number(a)), Some(Scalar::Number(b))) => Some(a.cmp(b)),
        (Some(Scalar::Text(a)), Some(Scalar::Text(b))) => Some(a.cmp(b)),
        (Some(Scalar::Bool(a)), Some(Scalar::Bool(b))) if a == b => Some(Ordering::Equal),
        (Some(Scalar::Null), Some(Scalar::Null)) => Some(Ordering::Equal),
        _ => None,
    };
    match op {
        CompareOp::Eq => order == Some(Ordering::Equal),
        CompareOp::Ne => order != Some(Ordering::Equal),
        CompareOp::Lt => order == Some(Ordering::Less),
        CompareOp::Le => matches!(order, Some(Ordering::Less | Ordering::Equal)),
        CompareOp::Gt => order == Some(Ordering::Greater),
        CompareOp::Ge => matches!(order, Some(Ordering::Greater | Ordering::Equal)),
    }
}

fn write_string(text: &str, out: &mut String) {
    out.push_str(&serde_json::Value::String(text.to_string()).to_string());
}

/// A variable's initial node: an empty object or array, or a null value
/// (also for a token no one has assigned, which `ReadFrom` can fill).
fn empty_node(kind: JsonKind) -> Node {
    match kind {
        JsonKind::Object => Node::Object(Vec::new()),
        JsonKind::Array => Node::Array(Vec::new()),
        JsonKind::Value | JsonKind::Token => Node::Scalar(Scalar::Null),
    }
}

/// Node ids and handles are unique across every arena, so a variable can be
/// given its handle when declared, before any arena maps it: copies of the
/// variable then share it, as AL's reference semantics require.
fn fresh_id() -> usize {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn scalar_of(value: &Value) -> Result<Scalar, JsonError> {
    Ok(match value {
        Value::Null | Value::Empty => Scalar::Null,
        Value::Boolean(b) => Scalar::Bool(*b),
        Value::Integer(n) | Value::BigInteger(n) => Scalar::Number(Decimal::from(*n)),
        Value::Decimal(d) => Scalar::Number(*d),
        Value::Text(t) | Value::Code(t) => Scalar::Text(t.clone()),
        Value::TextBuilder(t) => Scalar::Text(t.snapshot()),
        Value::Char(c) => Scalar::Text(c.to_string()),
        Value::Guid(g) => Scalar::Text(g.clone()),
        Value::Option { member, .. } => Scalar::Text(member.clone()),
        Value::Date(_) | Value::Time(_) | Value::UndefinedTime | Value::DateTime(_) => {
            Scalar::Text(crate::interpreter::dispatch::render_value_xml(value))
        }
        other => {
            return Err(JsonError::Unsupported(format!(
                "storing a {} in JSON",
                other.type_name()
            )))
        }
    })
}

/// The methods every JSON type has, lower case.
pub const JSON_COMMON_METHODS: &[&str] =
    &["writeto", "readfrom", "selecttoken", "clone", "astoken"];

/// The `JsonObject` methods besides [`JSON_COMMON_METHODS`], lower case.
pub const JSON_OBJECT_METHODS: &[&str] = &[
    "add",
    "get",
    "contains",
    "remove",
    "replace",
    "keys",
    "values",
    "gettext",
    "getinteger",
    "getbiginteger",
    "getdecimal",
    "getboolean",
    "getcode",
];

/// The `JsonArray` methods besides [`JSON_COMMON_METHODS`], lower case.
pub const JSON_ARRAY_METHODS: &[&str] = &[
    "add",
    "get",
    "count",
    "insert",
    "removeat",
    "set",
    "indexof",
    "gettext",
    "getinteger",
    "getbiginteger",
    "getdecimal",
    "getboolean",
    "getcode",
];

/// The `JsonToken` methods besides [`JSON_COMMON_METHODS`], lower case.
pub const JSON_TOKEN_METHODS: &[&str] = &[
    "isobject", "isarray", "isvalue", "asobject", "asarray", "asvalue",
];

/// The `JsonValue` methods besides [`JSON_COMMON_METHODS`], lower case.
pub const JSON_VALUE_METHODS: &[&str] = &[
    "astext",
    "ascode",
    "asinteger",
    "asbiginteger",
    "asdecimal",
    "asdate",
    "asboolean",
    "isnull",
    "isundefined",
    "setvalue",
    "setvaluetonull",
];

/// Methods each JSON type supports locally.
pub fn supports_json_method(kind: JsonKind, method: &str) -> bool {
    let own = match kind {
        JsonKind::Object => JSON_OBJECT_METHODS,
        JsonKind::Array => JSON_ARRAY_METHODS,
        JsonKind::Token => JSON_TOKEN_METHODS,
        JsonKind::Value => JSON_VALUE_METHODS,
    };
    JSON_COMMON_METHODS
        .iter()
        .chain(own)
        .any(|known| known.eq_ignore_ascii_case(method))
}

/// The handle and node behind the JSON variable `recv`, allocating both on
/// first use and storing the handle back on the variable.
fn node_of(
    recv: &str,
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Result<(JsonKind, usize, usize), String> {
    let json = match stack.lookup(recv) {
        Some(Value::Json(json)) => *json,
        _ => return Err(format!("'{recv}' is not a JSON variable")),
    };
    let handle = match json.handle {
        Some(handle) => handle,
        None => {
            let handle = fresh_id();
            if let Some(Value::Json(slot)) = stack.lookup_mut(recv) {
                slot.handle = Some(handle);
            }
            handle
        }
    };
    let node = ctx.json.target(handle, json.kind);
    Ok((json.kind, handle, node))
}

fn text_arg(value: Option<&Value>, what: &str) -> Result<String, String> {
    match value {
        Some(Value::Text(t) | Value::Code(t)) => Ok(t.clone()),
        Some(other) => Err(format!("{what} must be Text, got {}", other.type_name())),
        None => Err(format!("{what} is missing")),
    }
}

fn index_arg(value: Option<&Value>, len: usize, inclusive: bool) -> Result<usize, JsonError> {
    let index = match value {
        Some(Value::Integer(n)) => *n,
        _ => return Err("a JSON array index must be an Integer".to_string().into()),
    };
    let limit = if inclusive {
        len
    } else {
        len.saturating_sub(1)
    };
    usize::try_from(index)
        .ok()
        .filter(|index| *index <= limit && (inclusive || len > 0))
        .ok_or_else(|| {
            JsonError::Failed(format!(
                "index {index} is outside the JSON array of {len} elements"
            ))
        })
}

/// Why a JSON method did not complete.
enum JsonError {
    /// A conditional failure: `Get` of a missing key, `Add` of a key that
    /// exists, `ReadFrom` of text that is not JSON. BC raises it when the
    /// call's Boolean result is not used and returns false when it is. The
    /// message is the full text, with no method name added.
    Failed(String),
    /// Always a runtime error with the full text, no method name added.
    Invalid(String),
    /// Always a runtime error. Dispatch puts `{method}: ` before the message.
    Prefixed(String),
    /// Valid AL the local runtime does not follow, such as a JSONPath slice.
    /// `asserterror` does not catch it.
    Unsupported(String),
}

impl JsonError {
    /// Turns a conditional failure into one that dispatch prefixes.
    fn prefixed(self) -> Self {
        match self {
            JsonError::Failed(message) => JsonError::Prefixed(message),
            other => other,
        }
    }

    /// Puts the method name on a conditional failure, for sites where the
    /// failure still returns false in expression context.
    fn with_method(self, method: &str) -> Self {
        match self {
            JsonError::Failed(message) => JsonError::Failed(format!("{method}: {message}")),
            other => other,
        }
    }
}

impl From<String> for JsonError {
    fn from(message: String) -> Self {
        JsonError::Prefixed(message)
    }
}

impl From<&str> for JsonError {
    fn from(message: &str) -> Self {
        JsonError::Prefixed(message.to_string())
    }
}

/// What `JsonObject.Get<type>(Key, true)` returns for a missing key.
fn default_for_getter(as_type: &str) -> Option<Value> {
    Some(match as_type {
        "text" => Value::Text(String::new()),
        "code" => Value::Code(String::new()),
        "integer" => Value::Integer(0),
        "biginteger" => Value::BigInteger(0),
        "decimal" => Value::Decimal(Decimal::ZERO),
        "boolean" => Value::Boolean(false),
        _ => return None,
    })
}

/// `value.AsInteger()` and the typed getters: the scalar converted to `as`.
fn scalar_as(scalar: &Scalar, as_type: &str) -> Result<Value, JsonError> {
    let number = |scalar: &Scalar| match scalar {
        Scalar::Number(n) => Ok(*n),
        other => Err(format!("the JSON value {other:?} is not a number")),
    };
    Ok(match as_type {
        "text" => Value::Text(match scalar {
            Scalar::Text(t) => t.clone(),
            Scalar::Number(n) => n.normalize().to_string(),
            Scalar::Bool(b) => b.to_string(),
            Scalar::Null => return Err("the JSON value is null".into()),
        }),
        "code" => match scalar_as(scalar, "text")? {
            Value::Text(text) => Value::Code(text.to_uppercase()),
            other => other,
        },
        // The server rows json.value.asinteger.* (builtins_server.txt): a
        // text that holds a whole number converts, and a decimal rounds half
        // to even (4.5 to 4, 5.5 to 6, -5.5 to -6). BigInteger has no rows, so
        // it keeps refusing a fraction.
        "integer" => {
            let n = match scalar {
                // Server row json.object.getinteger.text (builtins_server.txt).
                Scalar::Text(text) => text.parse::<i64>().map(Decimal::from).map_err(|_| {
                    JsonError::Invalid(
                        "Unable to convert from Microsoft.Dynamics.Nav.Runtime.NavJsonValue to System.Int32.".to_string(),
                    )
                })?,
                other => number(other)?,
            };
            // Server row json.asinteger.big: a value past the Integer range
            // gives the conversion error.
            let whole = n
                .round_dp_with_strategy(0, rust_decimal::RoundingStrategy::MidpointNearestEven)
                .to_i32()
                .ok_or_else(|| {
                    JsonError::Invalid(
                        "Unable to convert from Microsoft.Dynamics.Nav.Runtime.NavJsonValue to System.Int32.".to_string(),
                    )
                })?;
            Value::Integer(i64::from(whole))
        }
        "biginteger" => {
            let n = number(scalar)?;
            let whole = n
                .trunc()
                .to_i64()
                .filter(|_| n.fract().is_zero())
                .ok_or_else(|| {
                    JsonError::Invalid(format!("the JSON value {n} is not an Integer"))
                })?;
            Value::BigInteger(whole)
        }
        "date" => match scalar {
            Scalar::Text(s) if !s.is_empty() => {
                crate::interpreter::dispatch::evaluate::parse_date(s, true).ok_or_else(|| {
                    JsonError::Unsupported("JsonValue.AsDate outside XML date format".into())
                })?
            }
            _ => {
                return Err(JsonError::Unsupported(
                    "JsonValue.AsDate without a date string".into(),
                ))
            }
        },
        "decimal" => Value::Decimal(number(scalar)?),
        "boolean" => match scalar {
            Scalar::Bool(b) => Value::Boolean(*b),
            other => return Err(format!("the JSON value {other:?} is not a Boolean").into()),
        },
        other => {
            return Err(JsonError::Unsupported(format!(
                "the JSON conversion to {other}"
            )))
        }
    })
}

/// Run `recv.method(args)` on a JSON variable. `var` results (the token of
/// `Get`, the text of `WriteTo`) go to `ctx.var_writebacks`. `statement`
/// says the call is a statement, where a failed operation is a runtime
/// error. Where its result is used, the result is false.
pub(crate) fn dispatch_json_method(
    recv: &str,
    method: &str,
    args: Vec<Value>,
    statement: bool,
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    match run(recv, method, &args, stack, ctx) {
        Ok(value) => Eval::Normal(value),
        Err(JsonError::Failed(_)) if !statement => Eval::Normal(Value::Boolean(false)),
        Err(JsonError::Failed(error) | JsonError::Invalid(error)) => match server_code(&error) {
            Some(code) => crate::interpreter::coded_error(error, code),
            None => eval_error(error),
        },
        Err(JsonError::Prefixed(error)) => eval_error(format!("{method}: {error}")),
        Err(JsonError::Unsupported(error)) => {
            crate::interpreter::unsupported_error(format!("{method}: {error}"))
        }
    }
}

/// The code the server gives with each JSON error text the runtime copies
/// from it (server rows json.object.*, json.array.get.out,
/// json.readfrom.bad.stmt, json.token.asobject.wrong, json.asinteger.texthalf).
fn server_code(message: &str) -> Option<&'static str> {
    const CODES: [(&str, &str); 5] = [
        (
            "The JSON object already contains the key ",
            "DuplicateJsonProperty",
        ),
        ("There is no property with the ", "JsonPropertyNotFound"),
        ("Unable to convert from ", "Conversion"),
        (
            "The data does not represent a valid JSON token.",
            "InvalidJsonData",
        ),
        ("Index out of bounds.", "IndexOutOfBounds"),
    ];
    CODES
        .iter()
        .find(|(start, _)| message.starts_with(start))
        .map(|(_, code)| *code)
}

fn run(
    recv: &str,
    method: &str,
    args: &[Value],
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Result<Value, JsonError> {
    let (kind, handle, node) = node_of(recv, stack, ctx)?;
    let lower = method.to_ascii_lowercase();
    ctx.var_writebacks.clear();
    let arena = &mut ctx.json;
    match lower.as_str() {
        "writeto" => {
            let text = arena.text_of(node)?;
            return Ok(match args {
                [] => Value::Text(text),
                _ => {
                    ctx.var_writebacks.push((0, Value::Text(text)));
                    Value::Boolean(true)
                }
            });
        }
        "readfrom" => {
            let text = text_arg(args.first(), "the JSON text")?;
            // Server row json.readfrom.bad.stmt (builtins_server.txt).
            let parsed = serde_json::from_str::<serde_json::Value>(&text).map_err(|_| {
                JsonError::Failed("The data does not represent a valid JSON token.".to_string())
            })?;
            let fits = match kind {
                JsonKind::Object => parsed.is_object(),
                JsonKind::Array => parsed.is_array(),
                JsonKind::Value => !parsed.is_object() && !parsed.is_array(),
                JsonKind::Token => true,
            };
            if !fits {
                return Err(JsonError::Failed(format!(
                    "{method}: the text does not hold a {}",
                    kind.name()
                )));
            }
            let imported = arena.import(&parsed)?;
            value::check_held_bytes(&format!("{}.ReadFrom", kind.name()))?;
            arena.targets.insert(handle, imported);
            return Ok(Value::Boolean(true));
        }
        "selecttoken" => {
            let path = text_arg(args.first(), "the path")?;
            // SelectToken fails unless exactly one token matches.
            let found = match arena.select(node, &path)?.as_slice() {
                [found] => *found,
                [] => {
                    return Err(JsonError::Failed(format!(
                        "{method}: no token matches the path '{path}'"
                    )))
                }
                several => {
                    return Err(JsonError::Failed(format!(
                        "{method}: the path '{path}' matches {} tokens",
                        several.len()
                    )))
                }
            };
            let token = arena.reference(JsonKind::Token, found);
            ctx.var_writebacks.push((1, token));
            return Ok(Value::Boolean(true));
        }
        "clone" => {
            let copy = arena.deep_copy(node)?;
            value::check_held_bytes(&format!("{}.Clone", kind.name()))?;
            return Ok(arena.reference(kind, copy));
        }
        "astoken" => return Ok(arena.reference(JsonKind::Token, node)),
        _ => {}
    }
    let current = arena.nodes[&node].clone();
    match (kind, lower.as_str(), current) {
        (JsonKind::Token, "isobject", current) => {
            Ok(Value::Boolean(matches!(current, Node::Object(_))))
        }
        (JsonKind::Token, "isarray", current) => {
            Ok(Value::Boolean(matches!(current, Node::Array(_))))
        }
        (JsonKind::Token, "isvalue", current) => {
            Ok(Value::Boolean(matches!(current, Node::Scalar(_))))
        }
        (JsonKind::Token, "asobject", Node::Object(_)) => {
            Ok(arena.reference(JsonKind::Object, node))
        }
        (JsonKind::Token, "asarray", Node::Array(_)) => Ok(arena.reference(JsonKind::Array, node)),
        (JsonKind::Token, "asvalue", Node::Scalar(_)) => Ok(arena.reference(JsonKind::Value, node)),
        // Server row json.token.asobject.wrong (builtins_server.txt).
        (JsonKind::Token, "asobject", _) => Err(JsonError::Invalid(
            "Unable to convert from Microsoft.Dynamics.Nav.Runtime.NavJsonToken to Microsoft.Dynamics.Nav.Runtime.NavJsonObject.".to_string(),
        )),
        (JsonKind::Token, "asarray" | "asvalue", _) => {
            Err(format!("the token is not a JSON {}", &lower[2..]).into())
        }
        (JsonKind::Object, "add", Node::Object(mut entries)) => {
            let key = text_arg(args.first(), "the key")?;
            if entries.iter().any(|(name, _)| *name == key) {
                return Err(JsonError::Failed(format!(
                    "The JSON object already contains the key '{key}'."
                )));
            }
            let child = arena.child_for(node, args.get(1).ok_or("the value is missing")?)?;
            entries.push((key, child));
            arena.set(node, Node::Object(entries));
            Ok(Value::Boolean(true))
        }
        (JsonKind::Object, "replace", Node::Object(mut entries)) => {
            let key = text_arg(args.first(), "the key")?;
            let Some(at) = entries.iter().position(|(name, _)| *name == key) else {
                return Err(JsonError::Failed(format!(
                    "There is no property with the '{key}' key on the JSON object."
                )));
            };
            entries[at].1 = arena.child_for(node, args.get(1).ok_or("the value is missing")?)?;
            arena.set(node, Node::Object(entries));
            Ok(Value::Boolean(true))
        }
        (JsonKind::Object, "remove", Node::Object(mut entries)) => {
            let key = text_arg(args.first(), "the key")?;
            let before = entries.len();
            entries.retain(|(name, _)| *name != key);
            let removed = entries.len() != before;
            arena.set(node, Node::Object(entries));
            Ok(Value::Boolean(removed))
        }
        (JsonKind::Object, "contains", Node::Object(entries)) => {
            let key = text_arg(args.first(), "the key")?;
            Ok(Value::Boolean(entries.iter().any(|(name, _)| *name == key)))
        }
        (JsonKind::Object, "get", Node::Object(entries)) => {
            let key = text_arg(args.first(), "the key")?;
            let (_, child) = entries
                .iter()
                .find(|(name, _)| *name == key)
                .ok_or_else(|| {
                    JsonError::Failed(format!(
                        "There is no property with the '{key}' key on the JSON object."
                    ))
                })?;
            let token = arena.reference(JsonKind::Token, *child);
            ctx.var_writebacks.push((1, token));
            Ok(Value::Boolean(true))
        }
        (JsonKind::Object, "keys", Node::Object(entries)) => Ok(Value::text_list(
            entries
                .into_iter()
                .map(|(key, _)| Value::Text(key))
                .collect(),
        )),
        (JsonKind::Object, "values", Node::Object(entries)) => Ok(Value::json_token_list(
            entries
                .into_iter()
                .map(|(_, child)| arena.reference(JsonKind::Token, child))
                .collect(),
        )),
        (JsonKind::Object, getter, Node::Object(entries)) if getter.starts_with("get") => {
            let key = text_arg(args.first(), "the key")?;
            let found = entries
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, child)| *child);
            let default_if_not_found = match args.get(1) {
                None => false,
                Some(Value::Boolean(flag)) => *flag,
                Some(other) => {
                    return Err(format!(
                        "DefaultIfNotFound must be a Boolean, got {}",
                        other.type_name()
                    )
                    .into())
                }
            };
            let Some(child) = found else {
                return match default_for_getter(&getter[3..]) {
                    Some(default) if default_if_not_found => Ok(default),
                    _ => Err(JsonError::Invalid(format!(
                        "There is no property with the '{key}' key on the JSON object."
                    ))),
                };
            };
            match &arena.nodes[&child] {
                Node::Scalar(scalar) => Ok(scalar_as(scalar, &getter[3..])?),
                _ => Err(format!("the value of '{key}' is not a JSON value").into()),
            }
        }
        (JsonKind::Array, "add", Node::Array(mut items)) => {
            let child = arena.child_for(node, args.first().ok_or("the value is missing")?)?;
            items.push(child);
            arena.set(node, Node::Array(items));
            Ok(Value::Boolean(true))
        }
        (JsonKind::Array, "insert", Node::Array(mut items)) => {
            let at = index_arg(args.first(), items.len(), true)
                .map_err(|error| error.with_method(method))?;
            let child = arena.child_for(node, args.get(1).ok_or("the value is missing")?)?;
            items.insert(at, child);
            arena.set(node, Node::Array(items));
            Ok(Value::Boolean(true))
        }
        (JsonKind::Array, "set", Node::Array(mut items)) => {
            let at = index_arg(args.first(), items.len(), false)
                .map_err(|error| error.with_method(method))?;
            items[at] = arena.child_for(node, args.get(1).ok_or("the value is missing")?)?;
            arena.set(node, Node::Array(items));
            Ok(Value::Boolean(true))
        }
        (JsonKind::Array, "removeat", Node::Array(mut items)) => {
            let at = index_arg(args.first(), items.len(), false)
                .map_err(|error| error.with_method(method))?;
            items.remove(at);
            arena.set(node, Node::Array(items));
            Ok(Value::Boolean(true))
        }
        (JsonKind::Array, "count", Node::Array(items)) => Ok(Value::Integer(items.len() as i64)),
        (JsonKind::Array, "get", Node::Array(items)) => {
            // Server row json.array.get.out (builtins_server.txt).
            let at = index_arg(args.first(), items.len(), false).map_err(|error| match error {
                JsonError::Failed(_) => JsonError::Failed("Index out of bounds.".to_string()),
                other => other,
            })?;
            let token = arena.reference(JsonKind::Token, items[at]);
            ctx.var_writebacks.push((1, token));
            Ok(Value::Boolean(true))
        }
        (JsonKind::Array, "indexof", Node::Array(items)) => {
            let wanted = match args.first() {
                // Server rows json.array.indexof and json.array.indexof.token:
                // a JSON argument is found when it is the element itself, and a
                // JsonValue with an equal value is not.
                Some(Value::Json(JsonRef {
                    handle: Some(handle),
                    kind,
                })) => {
                    let target = arena.target(*handle, *kind);
                    let at = items.iter().position(|item| *item == target);
                    return Ok(Value::Integer(at.map_or(-1, |at| at as i64)));
                }
                Some(other) => {
                    let probe = arena.child_for(node, other)?;
                    arena.text_of(probe)?
                }
                None => return Err("the value is missing".into()),
            };
            for (at, item) in items.iter().enumerate() {
                if arena.text_of(*item)? == wanted {
                    return Ok(Value::Integer(at as i64));
                }
            }
            Ok(Value::Integer(-1))
        }
        (JsonKind::Array, getter, Node::Array(items)) if getter.starts_with("get") => {
            // The typed getters return the value itself, so a bad index
            // is an error wherever the call is.
            let at = index_arg(args.first(), items.len(), false)
                .map_err(JsonError::prefixed)?;
            match &arena.nodes[&items[at]] {
                Node::Scalar(scalar) => Ok(scalar_as(scalar, &getter[3..])?),
                _ => Err(format!("element {at} is not a JSON value").into()),
            }
        }
        (JsonKind::Value, "isnull", Node::Scalar(scalar)) => {
            Ok(Value::Boolean(scalar == Scalar::Null))
        }
        (JsonKind::Value, "isundefined", _) => Ok(Value::Boolean(false)),
        (JsonKind::Value, "setvaluetonull", _) => {
            arena.set(node, Node::Scalar(Scalar::Null));
            Ok(Value::Empty)
        }
        (JsonKind::Value, "setvalue", _) => {
            let scalar = scalar_of(args.first().ok_or("the value is missing")?)?;
            arena.set(node, Node::Scalar(scalar));
            Ok(Value::Empty)
        }
        (JsonKind::Value, conversion, Node::Scalar(scalar)) if conversion.starts_with("as") => {
            Ok(scalar_as(&scalar, &conversion[2..])?)
        }
        (kind, _, _) => Err(JsonError::Unsupported(format!(
            "{}.{method} is not supported by the local runtime here",
            kind.name()
        ))),
    }
}

/// What `Clear` leaves in a JSON variable of `kind`: a reference to a new
/// empty node, so copies of the old reference keep the old node.
pub(crate) fn cleared(kind: JsonKind) -> Value {
    Value::Json(JsonRef {
        kind,
        handle: Some(fresh_id()),
    })
}

/// The zero value of a declared JSON type (`JsonObject`, ...).
pub(crate) fn default_for(type_name: &str) -> Option<Value> {
    let kind = match type_name.to_ascii_lowercase().as_str() {
        "jsonobject" => JsonKind::Object,
        "jsonarray" => JsonKind::Array,
        "jsontoken" => JsonKind::Token,
        "jsonvalue" => JsonKind::Value,
        _ => return None,
    };
    Some(Value::Json(JsonRef {
        kind,
        handle: Some(fresh_id()),
    }))
}

#[cfg(test)]
mod tests {
    use super::{unsupported_path_step, JsonArena, Node, Scalar, MAX_JSON_DEPTH};

    /// Run `body` on a thread with the interpreter's stack.
    fn on_interpreter_stack<T: Send + 'static>(body: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new()
            .stack_size(crate::interpreter::dispatch::INTERP_STACK_BYTES)
            .spawn(body)
            .expect("spawn the interpreter thread")
            .join()
            .expect("the interpreter thread returns")
    }

    /// Arrays nested `depth` levels around the number 1, and the outermost.
    fn chain(arena: &mut JsonArena, depth: usize) -> usize {
        let mut node = arena.push(Node::Scalar(Scalar::Number(1.into())));
        for _ in 0..depth {
            node = arena.push(Node::Array(vec![node]));
        }
        node
    }

    /// An array that holds itself, a cycle `Add` no longer makes (R13-RT-2).
    /// Writing or copying it recursed until the stack overflowed and the
    /// process aborted (SEC7-5). Both now stop at the depth limit with an
    /// error, and a path search visits each node once.
    #[test]
    fn a_cycle_in_the_arena_is_an_error_and_not_a_stack_overflow() {
        on_interpreter_stack(|| {
            let mut arena = JsonArena::default();
            let one = arena.push(Node::Scalar(Scalar::Number(1.into())));
            let array = arena.push(Node::Array(vec![one]));
            arena.set(array, Node::Array(vec![one, array]));
            let message = arena.text_of(array).expect_err("writing a cycle fails");
            assert!(message.contains("levels deep"), "{message}");
            let message = arena.deep_copy(array).expect_err("copying a cycle fails");
            assert!(message.contains("levels deep"), "{message}");
            assert!(!arena.holds(array, usize::MAX));
            let mut all = Vec::new();
            arena.self_and_descendants(array, &mut all);
            assert_eq!(all, vec![array, one]);
        });
    }

    /// A value as deep as the limit is written and copied.
    #[test]
    fn a_value_as_deep_as_the_limit_is_written_and_copied() {
        on_interpreter_stack(|| {
            let mut arena = JsonArena::default();
            let deepest = chain(&mut arena, MAX_JSON_DEPTH);
            let text = arena.text_of(deepest).expect("the value is written");
            assert_eq!(text.len(), 2 * MAX_JSON_DEPTH + 1);
            let copy = arena.deep_copy(deepest).expect("the value is copied");
            assert_eq!(arena.text_of(copy), Ok(text));
            let mut all = Vec::new();
            arena.self_and_descendants(deepest, &mut all);
            assert_eq!(all.len(), MAX_JSON_DEPTH + 1);
            let too_deep = chain(&mut arena, MAX_JSON_DEPTH + 1);
            assert!(arena.text_of(too_deep).is_err());
            assert!(arena.deep_copy(too_deep).is_err());
        });
    }

    #[test]
    fn paths_the_runtime_follows_and_the_steps_it_refuses() {
        for followed in [
            "",
            "$",
            "a.b",
            "$.a['b c'][0]",
            "$..c",
            "$..[0]",
            "$.a.*",
            "$.a[*]",
            "$.a[?(@.id == 'x' && @.n >= -1.5 || @.flag)]",
            "$.a[?(@.id == $.boss)]",
            "$.a[?(@ != null)]",
        ] {
            assert_eq!(unsupported_path_step(followed), None, "{followed}");
        }
        for (refused, step) in [
            ("$.a[0:2]", "[0:2]"),
            ("$.a[-1]", "[-1]"),
            ("$.a[0,1]", "[0,1]"),
            ("$['a','b']", "['a','b']"),
            ("$.a[?(@.id =~ /x/)]", "@.id =~ /x/"),
            ("$.a[?((@.n > 1))]", "(@.n > 1)"),
            ("$.a[?(!@.flag)]", "!@.flag"),
        ] {
            let message = unsupported_path_step(refused).unwrap_or_default();
            assert!(
                message.contains(&format!("'{step}'")),
                "{refused}: {message}"
            );
        }
    }
}
