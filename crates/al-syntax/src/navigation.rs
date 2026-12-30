//! AST navigation helpers for AL tree-sitter trees.

use super::traversal::walk_tree;
pub use super::types::SyntaxPosition as Position;
use crate::IdentifierText;
use tree_sitter::{Node, Tree};

/// Find the most specific node at a given LSP position.
///
/// `pos.character` is a UTF-16 code unit offset, while tree-sitter's
/// `Point.column` is a byte offset. The conversion requires the source
/// line, so the caller must pass the parsed source text along with the
/// tree. ASCII-only lines are equal in both representations; lines with
/// non-ASCII characters need the conversion to land on the correct node.
pub fn find_node_at_position<'a>(tree: &'a Tree, source: &str, pos: Position) -> Option<Node<'a>> {
    node_on_line(
        tree,
        source.lines().nth(pos.line as usize).unwrap_or(""),
        pos,
    )
}

impl crate::SourceLines<'_> {
    /// As [`find_node_at_position`], reusing the line index when looking
    /// up many positions in the same tree.
    pub fn node_at_position<'a>(&self, tree: &'a Tree, pos: Position) -> Option<Node<'a>> {
        node_on_line(tree, self.line(pos.line as usize), pos)
    }
}

pub(crate) fn point_on_line(line: &str, pos: Position) -> tree_sitter::Point {
    tree_sitter::Point {
        row: pos.line as usize,
        column: super::utf16_col_to_byte_offset(line, pos.character as usize),
    }
}

fn node_on_line<'a>(tree: &'a Tree, line: &str, pos: Position) -> Option<Node<'a>> {
    let point = point_on_line(line, pos);
    let root = tree.root_node();
    root.descendant_for_point_range(point, point)
}

#[derive(Debug, Clone)]
pub struct ObjectInfo {
    pub kind: String,
    pub id: Option<i64>,
    pub name: String,
    pub range: tree_sitter::Range,
}

#[derive(Debug, Clone)]
pub struct ProcedureInfo {
    pub name: String,
    pub range: tree_sitter::Range,
    pub parameters: Vec<ParameterInfo>,
    pub return_type: Option<String>,
    pub is_local: bool,
}

#[derive(Debug, Clone)]
pub struct ParameterInfo {
    pub name: String,
    pub type_name: String,
    pub is_var: bool,
}

impl std::fmt::Display for ParameterInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_var {
            write!(f, "var ")?;
        }
        write!(f, "{}: {}", self.name, self.type_name)
    }
}

/// Return true if the given node kind is a recognized AL object type keyword.
///
/// Uses the data-driven token_classification lookup instead of a hardcoded list.
fn is_object_type_kind(kind: &str) -> bool {
    if kind == "object_keyword" {
        return true;
    }
    super::language_data::is_object_keyword_node(kind)
}

/// The 0-based row of the `procedure`/`function` keyword in a declaration node.
///
/// tree-sitter-al puts `repeat($.attribute)` inside `procedure_declaration`
/// (grammar.js, `procedure_declaration`), so the node's own `start_position()`
/// is the first attribute's line. For
///
/// ```al
/// [EventSubscriber(ObjectType::Codeunit, Codeunit::"Sales-Post", 'OnAfterPost', '', false, false)]
/// procedure HandlePost()
/// ```
///
/// the node starts on the attribute line, one above the signature — and with
/// several attributes, further above still. Subscribers and `[Test]`
/// procedures are exactly the ones that carry attributes, so anything
/// reporting "the procedure's line" has to ask for the keyword.
///
/// `None` for a node that is not a procedure-like declaration.
pub fn procedure_keyword_row(node: Node) -> Option<usize> {
    let mut cursor = node.walk();
    let keyword = node
        .children(&mut cursor)
        .find(|child| matches!(child.kind(), "kw_procedure" | "kw_function"));
    if let Some(keyword) = keyword {
        return Some(keyword.start_position().row);
    }
    // `procedure_declaration` wraps `event_procedure_declaration`, which holds
    // the keyword.
    let mut inner_cursor = node.walk();
    let nested = node
        .children(&mut inner_cursor)
        .find(|child| child.kind() == "event_procedure_declaration");
    match nested {
        Some(inner) => procedure_keyword_row(inner),
        None => None,
    }
}

/// Read one `object_declaration` node into an [`ObjectInfo`].
pub(crate) fn object_declaration_info(node: Node, source: &[u8]) -> ObjectInfo {
    let mut kind = String::new();
    if let Some(kind_node) = node.child_by_field_name("kind") {
        kind = kind_node.kind().to_string();
        if kind == "object_keyword" {
            if let Ok(text) = kind_node.utf8_text(source) {
                kind = text.to_lowercase();
            }
        } else {
            kind = kind.strip_prefix("kw_").unwrap_or(&kind).to_string();
        }
    }

    let id = node
        .child_by_field_name("id")
        .and_then(|id_node| id_node.utf8_text(source).ok())
        .and_then(|text| text.parse::<i64>().ok());

    ObjectInfo {
        kind,
        id,
        name: super::extract_object_name(node, source).unwrap_or_default(),
        range: node.range(),
    }
}

/// Every top-level object declaration in the tree, in document order.
///
/// AL allows several objects in one `.al` file — a setup table followed by its
/// card page is routine. Callers that hold a position, a name or a kind must
/// use this and pick the matching declaration; [`find_object_declaration`]
/// answers only for the first one.
pub fn find_object_declarations(tree: &Tree, text: &str) -> Vec<ObjectInfo> {
    let root = tree.root_node();
    let source = text.as_bytes();
    let mut cursor = root.walk();
    let infos: Vec<ObjectInfo> = root
        .children(&mut cursor)
        .filter(|child| child.kind() == "object_declaration")
        .map(|child| object_declaration_info(child, source))
        .collect();
    if !infos.is_empty() {
        return infos;
    }
    find_object_declaration(tree, text).into_iter().collect()
}

/// Find the first object declaration in the tree.
///
/// Handles all AL object types: table, page, codeunit, report, query, xmlport,
/// enum, interface, permissionset, profile, pagecustomization, controladdin,
/// tableextension, pageextension, reportextension, enumextension,
/// permissionsetextension, entitlement, profileextension, dotnet.
///
/// A file with several objects has only its first one described here; use
/// [`find_object_declarations`] for the rest.
pub fn find_object_declaration(tree: &Tree, text: &str) -> Option<ObjectInfo> {
    let root = tree.root_node();
    let source = text.as_bytes();

    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if child.kind() == "object_declaration" {
            return Some(object_declaration_info(child, source));
        }
    }

    // Some grammar variants expose the object type directly at the root.
    let child = root.child(0)?;
    let kind = child.kind().to_string();

    if !is_object_type_kind(&kind) && kind != "object_declaration" {
        return None;
    }

    let mut id = None;
    let name = super::extract_object_name(child, source).unwrap_or_default();

    for i in 0..child.child_count() {
        let c = match child.child(i) {
            Some(c) => c,
            None => continue,
        };
        if c.kind() == "integer" {
            if let Ok(n) = c.utf8_text(source).unwrap_or("0").parse::<i64>() {
                id = Some(n);
            }
        }
    }

    Some(ObjectInfo {
        kind,
        id,
        name,
        range: child.range(),
    })
}

pub fn find_procedure_at(tree: &Tree, text: &str, pos: Position) -> Option<ProcedureInfo> {
    let node = find_node_at_position(tree, text, pos)?;
    let source = text.as_bytes();

    let mut current = node;
    loop {
        if let Some(info) = procedure_info(current, source) {
            return Some(info);
        }
        current = current.parent()?;
    }
}

/// The [`ProcedureInfo`] of a `procedure_declaration` or
/// `trigger_declaration` node, `None` for any other node.
pub fn procedure_info(node: Node, source: &[u8]) -> Option<ProcedureInfo> {
    if !matches!(node.kind(), "procedure_declaration" | "trigger_declaration") {
        return None;
    }
    let name = node
        .child_by_field_name("name")
        .and_then(|n| crate::node_text_clean(n, source))
        .unwrap_or_default();
    Some(ProcedureInfo {
        name,
        range: node.range(),
        parameters: extract_parameters(node, source),
        return_type: extract_return_type(node, source),
        is_local: check_is_local(node, source),
    })
}

pub fn find_variable_references(tree: &Tree, text: &str, name: &str) -> Vec<tree_sitter::Range> {
    find_variable_references_under(tree.root_node(), text, name)
}

/// [`find_variable_references`] under one node.
///
/// A whole-workspace query that reports which object a reference belongs to
/// runs this over each object declaration of the file, because a file may hold
/// several objects and the whole-tree form cannot say which one a hit is in.
pub fn find_variable_references_under(
    root: Node<'_>,
    text: &str,
    name: &str,
) -> Vec<tree_sitter::Range> {
    let source = text.as_bytes();
    let mut refs = Vec::new();
    find_refs_iterative(root, source, name, &mut refs);
    // The AL grammar wraps some identifiers in a `name` node whose span is
    // identical to the inner `identifier`/`quoted_identifier`. Both kinds match
    // the predicate in `find_refs_iterative`, so the same source span was
    // collected twice — double-counting every reference and inflating
    // `rename`'s reported edit count to exactly 2×. A
    // reference is unique by its byte span; drop exact-span duplicates.
    let mut seen = std::collections::HashSet::new();
    refs.retain(|r| seen.insert((r.start_byte, r.end_byte)));
    refs
}

/// Count every identifier occurrence in the tree, keyed by lowercased name.
///
/// Same predicate and same span de-duplication as
/// [`find_variable_references`], answered for every name in one walk. Asking
/// `find_variable_references` once per name over F files is one full tree walk
/// per (name, file) pair; a permission set with 300 grants over a 2000-file
/// project did 600 000 walks for its first check and the same again for its
/// second.
pub fn count_identifier_occurrences(
    tree: &Tree,
    text: &str,
) -> std::collections::HashMap<String, usize> {
    let source = text.as_bytes();
    let mut seen: std::collections::HashSet<(usize, usize)> = std::collections::HashSet::new();
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    walk_tree(tree.root_node(), &mut |node| {
        if !crate::binding::is_reference_name(node, source) {
            return;
        }
        let Ok(node_text) = node.utf8_text(source) else {
            return;
        };
        let clean = crate::clean_identifier(node_text);
        if clean.is_empty() {
            return;
        }
        let range = node.range();
        if !seen.insert((range.start_byte, range.end_byte)) {
            return;
        }
        *counts.entry(clean.identifier_key()).or_default() += 1;
    });
    counts
}

/// Find references to an event raised through `[EventSubscriber(...)]`
/// attributes whose target event name equals `event_name`.
///
/// In AL a subscriber names its target event with a *string literal* — e.g.
/// `[EventSubscriber(ObjectType::Codeunit, "Pub", 'OnFooEvent', '', false, false)]`
/// — not an identifier.
///
/// Scope is deliberately narrow to avoid false positives: only the event-name
/// argument (the 3rd positional argument) of an `EventSubscriber`
/// attribute is matched, so unrelated string literals that happen to equal
/// `event_name` are never reported.
pub fn find_event_subscriber_references(
    tree: &Tree,
    text: &str,
    event_name: &str,
) -> Vec<tree_sitter::Range> {
    find_event_subscriber_attributes(tree, text)
        .into_iter()
        .filter_map(|attribute| attribute.event)
        .filter(|event| event.name.is_identifier(event_name))
        .map(|event| event.range)
        .collect()
}

/// One name argument of an `[EventSubscriber(...)]` attribute.
#[derive(Debug, Clone)]
pub struct SubscriberArgument {
    /// The name with its quotes, `Type::` prefix and `''` escapes removed.
    pub name: String,
    /// Only a bare integer can denote an object ID. A quoted numeric name
    /// such as `Codeunit::"50104"` has the same cleaned text but names another object.
    pub numeric_id: Option<i64>,
    /// The range of the token spelling the name: the `'…'` literal for the
    /// event and element arguments, the identifier after `::` for the object.
    pub range: tree_sitter::Range,
}

/// The name arguments of one `[EventSubscriber(...)]` attribute.
///
/// The positional order is
/// `(ObjectType, Object, Event, Element, …)`.
#[derive(Debug, Clone)]
pub struct EventSubscriberAttribute {
    /// The object kind named by the 1st argument (`ObjectType::Codeunit` →
    /// `Codeunit`), empty when the argument is missing.
    pub object_type: String,
    /// The publisher object (2nd argument), e.g. `Codeunit::"Sales-Post"`.
    pub object: Option<SubscriberArgument>,
    /// The event name (3rd argument), a string literal.
    pub event: Option<SubscriberArgument>,
    /// The element the event belongs to (4th argument), a string literal that
    /// names a table field for the field-level table events and is `''`
    /// otherwise.
    pub element: Option<SubscriberArgument>,
}

/// Every `[EventSubscriber(...)]` attribute in `tree`, with the ranges of the
/// arguments that name a renameable symbol.
///
/// A subscriber names its target with *string literals* and a `Type::Name`
/// scope reference, not with identifiers, so the identifier walk behind
/// [`find_variable_references`] cannot see any of them. `references` and
/// `rename` both need them, and both need the same ones, or Find All
/// References and Rename disagree about what a symbol's references are.
pub fn find_event_subscriber_attributes(tree: &Tree, text: &str) -> Vec<EventSubscriberAttribute> {
    let source = text.as_bytes();
    let mut found = Vec::new();
    walk_tree(tree.root_node(), &mut |node| {
        if let Some(attribute) = event_subscriber_attribute(node, source) {
            found.push(attribute);
        }
    });
    found
}

/// Read one EventSubscriber from its grammar arguments. Comments and commas
/// inside them are trivia or literal contents, not argument boundaries.
pub fn event_subscriber_attribute(
    node: Node<'_>,
    source: &[u8],
) -> Option<EventSubscriberAttribute> {
    if node.kind() != "attribute" {
        return None;
    }
    let name = node.child_by_field_name("name")?.utf8_text(source).ok()?;
    if !name.eq_ignore_ascii_case("EventSubscriber") {
        return None;
    }
    let mut cursor = node.walk();
    let list = node
        .children(&mut cursor)
        .find(|n| n.kind() == "attribute_argument_list")?;
    let mut cursor = list.walk();
    let mut args = list
        .children(&mut cursor)
        .filter(|n| n.kind() == "attribute_argument");
    let argument = |arg: Node<'_>| {
        let token = subscriber_name_token(arg);
        let text = token.utf8_text(source).ok()?;
        Some(SubscriberArgument {
            name: crate::clean_attr_arg(text),
            numeric_id: arg.utf8_text(source).ok()?.trim().parse().ok(),
            range: token.range(),
        })
    };
    Some(EventSubscriberAttribute {
        object_type: args
            .next()
            .and_then(argument)
            .map(|arg| arg.name)
            .unwrap_or_default(),
        object: args.next().and_then(argument),
        event: args.next().and_then(argument),
        element: args.next().and_then(argument),
    })
}

/// The node spelling an attribute argument's name.
///
/// The last member of a scope expression names the object. In
/// Codeunit::Food.Produce.Orchard the namespace must survive an object rename.
/// String literals and bare integer IDs are the whole argument.
fn subscriber_name_token(argument: Node<'_>) -> Node<'_> {
    fn scope_member<'a>(node: Node<'a>) -> Option<Node<'a>> {
        if node.kind() == "postfix_expression" {
            let mut cursor = node.walk();
            let mut member = None;
            for child in node.children(&mut cursor) {
                match child.kind() {
                    "scope_suffix" => member = child.child_by_field_name("member"),
                    "member_suffix" if member.is_some() => {
                        member = child.child_by_field_name("member")
                    }
                    _ => {}
                }
            }
            return member;
        }
        let mut cursor = node.walk();
        let found = node.named_children(&mut cursor).find_map(scope_member);
        found
    }
    scope_member(argument).unwrap_or(argument)
}

/// One procedure name in a `[HandlerFunctions('A,B')]` list.
#[derive(Debug, Clone)]
pub struct HandlerListEntry {
    /// The name, with `''` read as `'`.
    pub name: String,
    /// The name inside the string literal, without the quotes of the literal,
    /// the commas and the spaces around the name.
    pub range: tree_sitter::Range,
}

/// The entries of `attribute` when it is a `[HandlerFunctions(...)]`
/// attribute, otherwise an empty list.
///
/// Microsoft's compiler splits the string at each comma and compares each part
/// with the procedure names of the same codeunit. It refuses a space around a
/// part (AL0499, AL0500), which this function leaves out of the entry.
pub fn handler_list_entries(attribute: Node<'_>, source: &[u8]) -> Vec<HandlerListEntry> {
    let is_handler_list = attribute.kind() == "attribute"
        && attribute
            .child_by_field_name("name")
            .and_then(|name| name.utf8_text(source).ok())
            .is_some_and(|name| name.trim().eq_ignore_ascii_case("HandlerFunctions"));
    let mut entries = Vec::new();
    if !is_handler_list {
        return entries;
    }
    walk_tree(attribute, &mut |node| {
        if node.kind() != "string" {
            return;
        }
        let Some(list) = node
            .utf8_text(source)
            .ok()
            .and_then(|text| text.strip_prefix('\'')?.strip_suffix('\''))
        else {
            return;
        };
        let mut offset = 1;
        for part in list.split(',') {
            let name = part.trim();
            let before = offset + part.len() - part.trim_start().len();
            offset += part.len() + 1;
            if name.is_empty() {
                continue;
            }
            // A string literal is on one line.
            let start = node.start_position();
            entries.push(HandlerListEntry {
                name: name.replace("''", "'"),
                range: tree_sitter::Range {
                    start_byte: node.start_byte() + before,
                    end_byte: node.start_byte() + before + name.len(),
                    start_point: tree_sitter::Point {
                        row: start.row,
                        column: start.column + before,
                    },
                    end_point: tree_sitter::Point {
                        row: start.row,
                        column: start.column + before + name.len(),
                    },
                },
            });
        }
    });
    entries
}

fn find_refs_iterative(
    root: Node,
    source: &[u8],
    target_name: &str,
    refs: &mut Vec<tree_sitter::Range>,
) {
    walk_tree(root, &mut |node| {
        if crate::binding::is_reference_name(node, source) {
            if let Ok(text) = node.utf8_text(source) {
                let text_clean = crate::clean_identifier(text);
                if text_clean.is_identifier(target_name) {
                    refs.push(node.range());
                }
            }
        }
    });
}

/// Count call-site references to a procedure name within the tree.
///
/// Unlike `find_variable_references`, this function is context-aware. It only
/// counts identifier nodes that appear in actual call positions:
///
/// - Bare call: `ProcName()` — identifier is the sole child of `primary_expression`
///   whose sibling in `postfix_expression` is a `call_suffix`.
/// - Member call: `Obj.ProcName()` — identifier is the `member` field of a
///   `member_call_suffix` node.
/// - Scope call: `Enum::Value` — identifier is the `member` field of a
///   `scope_call_suffix` node.
///
/// Specifically excluded:
/// - `Rec.Name` (field access via `member_suffix`, not `member_call_suffix`)
/// - The `name` node inside `procedure_declaration` (the declaration itself)
/// - Variable declarations, parameter lists, type references, etc.
pub fn count_call_references(tree: &Tree, text: &str, name: &str) -> usize {
    let root = tree.root_node();
    let source = text.as_bytes();
    let mut count = 0usize;
    count_call_refs_iterative(root, source, name, &mut count);
    count
}

/// Collect every call-site identifier name (lowercased) reachable from `tree`.
///
/// Single-pass companion to `count_call_references`: instead of asking
/// "is this one name called here?" N times, walk the tree once and collect
/// the full set of called names. Call-site classification is the same as
/// `count_call_references` (bare/member/scope calls only — field access is
/// excluded). Names are lowercased so callers can do case-insensitive
/// membership checks without per-query allocation.
///
pub fn collect_call_site_names(tree: &Tree, text: &str) -> std::collections::HashSet<String> {
    collect_call_site_names_in(tree.root_node(), text)
}

/// [`collect_call_site_names`] for the subtree under `root`, such as one
/// object of a file that holds several.
pub fn collect_call_site_names_in(
    root: tree_sitter::Node<'_>,
    text: &str,
) -> std::collections::HashSet<String> {
    let source = text.as_bytes();
    let mut names = std::collections::HashSet::new();
    walk_tree(root, &mut |node| {
        if is_callee_name(node) {
            if let Ok(t) = node.utf8_text(source) {
                if is_call_reference(node) {
                    names.insert(crate::clean_identifier(t).identifier_key());
                }
            }
        }
    });
    names
}

/// Collect every call-site identifier and its exact syntax range.
///
/// This is the range-preserving companion to [`collect_call_site_names`]. It
/// applies the same call-position filter, so field access, declarations, type
/// references, and variable names are not returned.
pub fn collect_call_sites(tree: &Tree, text: &str) -> Vec<(String, tree_sitter::Range)> {
    let root = tree.root_node();
    let source = text.as_bytes();
    let mut calls = Vec::new();
    walk_tree(root, &mut |node| {
        if is_call_reference(node) {
            if let Ok(name) = node.utf8_text(source) {
                calls.push((crate::clean_identifier(name).identifier_key(), node.range()));
            }
        }
    });
    calls
}

/// Count call-site references to `target_name` in the AST rooted at `root`.
fn count_call_refs_iterative(root: Node, source: &[u8], target_name: &str, count: &mut usize) {
    walk_tree(root, &mut |node| {
        if is_callee_name(node) {
            if let Ok(text) = node.utf8_text(source) {
                let text_clean = crate::clean_identifier(text);
                if text_clean.is_identifier(target_name) && is_call_reference(node) {
                    *count += 1;
                }
            }
        }
    });
}

/// Whether `node` can be the name of a call: an identifier, or a keyword
/// such as `Code` or `Index` that is also the name of a procedure.
fn is_callee_name(node: Node) -> bool {
    matches!(
        node.kind(),
        "identifier" | "quoted_identifier" | "type_keyword" | "object_keyword" | "control_keyword"
    )
}

/// Whether `node` is the name of a call with an argument list: `Foo()`,
/// `Recv.Foo()` or `T::Foo()`. A field access such as `Rec.Name` and the
/// name in a declaration are not calls.
pub fn is_call_reference(node: Node) -> bool {
    let mut current = node;
    is_call_reference_with_parents(
        node,
        std::iter::from_fn(|| {
            current = current.parent()?;
            Some(current)
        }),
    )
}

/// [`is_call_reference`] for a walk that already knows the parents, from
/// the immediate parent to the root.
pub fn is_call_reference_with_parents<'tree>(
    node: Node<'tree>,
    mut parents: impl Iterator<Item = Node<'tree>>,
) -> bool {
    if !is_callee_name(node) {
        return false;
    }
    let Some(parent) = parents.next() else {
        return false;
    };
    let (callee, parent) = if parent.kind() == "name" {
        let Some(outer) = parents.next() else {
            return false;
        };
        (parent, outer)
    } else {
        (node, parent)
    };
    match parent.kind() {
        "primary_expression" => parents.next().is_some_and(|postfix| {
            let mut cursor = postfix.walk();
            let called = postfix
                .children(&mut cursor)
                .any(|c| c.kind() == "call_suffix");
            postfix.kind() == "postfix_expression" && called
        }),
        "member_call_suffix" | "scope_call_suffix" => {
            parent.child_by_field_name("member") == Some(callee)
        }
        // A section head such as `field(Name; Expr)`, an index and the list
        // after `in` are flat runs of tokens without expression nodes. A call
        // there is a name directly followed by a `parenthesized_block`.
        "parenthesized_block" | "bracketed_block" => {
            node.next_sibling()
                .is_some_and(|next| next.kind() == "parenthesized_block")
                && holds_expressions(parent, parents)
        }
        _ => false,
    }
}

/// True when `block` is the head of an `object_section` such as a page
/// `field(...)` or a report `column(...)`, an index or a list in code,
/// possibly through nested blocks.
fn holds_expressions<'tree>(
    block: Node<'tree>,
    parents: impl Iterator<Item = Node<'tree>>,
) -> bool {
    let mut current = block;
    for parent in parents {
        match parent.kind() {
            "parenthesized_block" | "bracketed_block" => current = parent,
            "object_section" => return current.kind() == "parenthesized_block",
            "index_suffix" | "primary_expression" => return true,
            _ => return false,
        }
    }
    false
}

fn extract_parameters(node: Node, source: &[u8]) -> Vec<ParameterInfo> {
    let mut params = Vec::new();

    let param_list = match node.child_by_field_name("parameters") {
        Some(pl) => pl,
        None => return params,
    };

    let mut cursor = param_list.walk();
    for child in param_list.children(&mut cursor) {
        if child.kind() == "parameter" {
            let is_var = {
                let mut pc = child.walk();
                let result = child.children(&mut pc).any(|c| c.kind() == "kw_var");
                result
            };

            let name = child
                .child_by_field_name("name")
                .and_then(|n| crate::node_text_clean(n, source))
                .unwrap_or_default();

            let type_name = child
                .child_by_field_name("type")
                .and_then(|n| n.utf8_text(source).ok())
                .unwrap_or("")
                .to_string();

            params.push(ParameterInfo {
                name,
                type_name,
                is_var,
            });
        }
    }
    params
}

/// Extract return type from a procedure/trigger declaration.
fn extract_return_type(node: Node, source: &[u8]) -> Option<String> {
    node.child_by_field_name("return_type")
        .and_then(|n| n.utf8_text(source).ok())
        .map(|s| s.to_string())
}

/// Check if a procedure is local (has `local` modifier).
fn check_is_local(node: Node, source: &[u8]) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "member_modifier" || child.kind() == "kw_local" {
            if let Ok(text) = child.utf8_text(source) {
                if text.eq_ignore_ascii_case("local") {
                    return true;
                }
            }
        }
    }
    false
}

/// Collect names used as the member portion of an AST member access
/// (`Receiver.Member`). Comments, string literals, declaration headers, and
/// unrelated punctuation never enter the result because only `member_suffix`
/// nodes are inspected.
pub fn collect_member_access_names(tree: &Tree, source: &str) -> std::collections::HashSet<String> {
    let bytes = source.as_bytes();
    let mut names = std::collections::HashSet::new();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.kind() == "member_suffix" {
            if let Some(member) = node.child_by_field_name("member") {
                if let Some(name) = super::node_text_clean(member, bytes) {
                    names.insert(name.identifier_key());
                }
            }
            continue;
        }
        // Some declaration headers (notably page/report `field(...)`
        // arguments) are intentionally represented by the grammar as generic
        // parenthesized blocks rather than expression nodes. Their `Rec.Field`
        // shape is still structural: an operator node containing exactly `.`
        // followed by a name token. Include that form without falling back to
        // raw source scanning.
        if node.kind() == "operator" && node.utf8_text(bytes).ok().map(str::trim) == Some(".") {
            if let Some(member) = node.next_named_sibling() {
                if matches!(
                    member.kind(),
                    "name"
                        | "name_or_keyword"
                        | "identifier"
                        | "quoted_identifier"
                        | "object_keyword"
                        | "type_keyword"
                        | "metadata_keyword"
                        | "property_keyword"
                        | "keyword"
                ) {
                    if let Some(name) = super::node_text_clean(member, bytes) {
                        names.insert(name.identifier_key());
                    }
                }
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    names
}

/// Collect bare names that occur as primary expressions. This is useful for
/// object-local semantic checks where an unqualified identifier can denote a
/// member of the current object. Member suffixes are intentionally excluded so
/// a local `Name` is not confused with `Customer.Name`.
pub fn collect_primary_expression_names(
    tree: &Tree,
    source: &str,
) -> std::collections::HashSet<String> {
    collect_primary_expression_names_under(tree.root_node(), source)
}

/// [`collect_primary_expression_names`] under one node.
pub fn collect_primary_expression_names_under(
    root: Node<'_>,
    source: &str,
) -> std::collections::HashSet<String> {
    let mut names = std::collections::HashSet::new();
    collect_primary_expression_names_into(root, source.as_bytes(), &mut names);
    names
}

/// [`collect_primary_expression_names`] over one subtree, accumulating into
/// `names`, for callers that walk several scopes of one file.
pub(crate) fn collect_primary_expression_names_into(
    root: Node<'_>,
    source: &[u8],
    names: &mut std::collections::HashSet<String>,
) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "primary_expression" {
            if let Some(child) = node.named_child(0) {
                if matches!(
                    child.kind(),
                    "name"
                        | "name_or_keyword"
                        | "identifier"
                        | "quoted_identifier"
                        | "object_keyword"
                        | "type_keyword"
                        | "metadata_keyword"
                        | "property_keyword"
                        | "keyword"
                ) {
                    if let Some(name) = super::node_text_clean(child, source) {
                        names.insert(name.identifier_key());
                    }
                    continue;
                }
            }
        }

        // FOR/FOREACH iterator fields are name_or_keyword nodes rather than
        // primary expressions, but the loop machinery itself is a meaningful use.
        if matches!(node.kind(), "for_statement" | "foreach_statement") {
            if let Some(iterator) = node.child_by_field_name("iterator") {
                if let Some(name) = super::node_text_clean(iterator, source) {
                    names.insert(name.identifier_key());
                }
            }
        }

        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AlParser;

    #[test]
    fn subscriber_names_keep_their_spelling_and_select_only_the_final_token() {
        for (selector, name, spelling, numeric_id) in [
            ("50104", "50104", "50104", Some(50104)),
            (r#"Codeunit::"50104""#, "50104", r#""50104""#, None),
            (
                r#"Codeunit::Food.Produce."Orchard ""A"".""#,
                r#"Orchard "A"."#,
                r#""Orchard ""A"".""#,
                None,
            ),
            (
                "Codeunit::/* comment */ Orchard",
                "Orchard",
                "Orchard",
                None,
            ),
        ] {
            let text = format!(
                "codeunit 50100 Subs {{ [eventsubscriber(ObjectType::Codeunit, /* source, type */ {selector}, /* hook */ 'OnPick', 'Farmer''s, field', false, false)] local procedure Log() begin end; }}"
            );
            let tree = AlParser::parse_quick(&text).tree;
            assert!(!tree.root_node().has_error(), "{selector}");
            let mut attrs = find_event_subscriber_attributes(&tree, &text);
            assert_eq!(attrs.len(), 1);
            let attr = attrs.pop().unwrap();
            assert_eq!(attr.object_type, "Codeunit");
            let object = attr.object.unwrap();
            assert_eq!(object.name, name);
            assert_eq!(object.numeric_id, numeric_id);
            assert_eq!(
                &text[object.range.start_byte..object.range.end_byte],
                spelling
            );
            assert_eq!(attr.event.unwrap().name, "OnPick");
            assert_eq!(attr.element.unwrap().name, "Farmer's, field");
        }
    }

    /// The grammar nests `repeat($.attribute)` inside `procedure_declaration`,
    /// so the node's own row is the first attribute's line. Subscribers and
    /// `[Test]` procedures always carry one.
    #[test]
    fn procedure_keyword_row_skips_the_attributes() {
        let src = "codeunit 50100 \"Subs\"\n\
                   {\n\
                   \x20   [EventSubscriber(ObjectType::Codeunit, Codeunit::\"Sales-Post\", 'OnAfterPost', '', false, false)]\n\
                   \x20   [Obsolete('gone')]\n\
                   \x20   local procedure HandlePost()\n\
                   \x20   begin\n\
                   \x20   end;\n\
                   \x20\n\
                   \x20   procedure Plain()\n\
                   \x20   begin\n\
                   \x20   end;\n\
                   }\n";
        let parsed = AlParser::parse_quick(src);
        let mut rows = Vec::new();
        crate::walk_tree(parsed.tree.root_node(), &mut |node| {
            if node.kind() == "procedure_declaration" {
                rows.push((node.start_position().row, procedure_keyword_row(node)));
            }
        });
        assert_eq!(
            rows,
            vec![(2, Some(4)), (8, Some(8))],
            "the attributed procedure's node starts two lines above its keyword"
        );
    }

    /// The one-pass count has to agree with the per-name query it replaces,
    /// including its span de-duplication of the `name`/`identifier` pair.
    #[test]
    fn identifier_counts_match_the_per_name_query() {
        let src = "codeunit 50100 \"Ship Mgt\"\n\
                   {\n\
                   \x20   procedure Post(var Cust: Record Customer)\n\
                   \x20   var\n\
                   \x20       \"Ship Log\": Record \"Ship Log\";\n\
                   \x20   begin\n\
                   \x20       Cust.Modify();\n\
                   \x20       \"Ship Log\".Insert();\n\
                   \x20       Post(Cust);\n\
                   \x20   end;\n\
                   }\n";
        let parsed = AlParser::parse_quick(src);
        let counts = count_identifier_occurrences(&parsed.tree, src);

        for name in ["Ship Mgt", "Post", "Cust", "Customer", "Ship Log", "Modify"] {
            assert_eq!(
                counts.get(&name.to_lowercase()).copied().unwrap_or(0),
                find_variable_references(&parsed.tree, src, name).len(),
                "count for {name}"
            );
        }
        assert_eq!(counts.get("post"), Some(&2), "declaration plus one call");
    }

    #[test]
    fn procedure_keyword_row_is_none_for_a_non_procedure_node() {
        let src = "codeunit 50100 \"X\" { }\n";
        let parsed = AlParser::parse_quick(src);
        assert_eq!(procedure_keyword_row(parsed.tree.root_node()), None);
    }

    /// `"Do ""It"" Now"` names the procedure `Do "It" Now`. A caller that
    /// strips quote runs instead reports the escaped spelling, so rename and
    /// find-references miss the declaration.
    #[test]
    fn names_containing_a_doubled_quote_are_unescaped() {
        let src = "codeunit 50100 Test\n\
                   {\n\
                   \x20   procedure \"Do \"\"It\"\" Now\"(\"Arg \"\"One\"\"\": Integer)\n\
                   \x20   begin\n\
                   \x20   end;\n\
                   }\n";
        let mut parser = AlParser::new();
        let result = parser.parse(src);

        let info = find_procedure_at(
            &result.tree,
            src,
            Position {
                line: 2,
                character: 16,
            },
        )
        .expect("should find the procedure");

        assert_eq!(info.name, r#"Do "It" Now"#);
        assert_eq!(info.parameters[0].name, r#"Arg "One""#);
    }

    #[test]
    fn call_site_names_are_unescaped() {
        let src = "codeunit 50100 Test\n\
                   {\n\
                   \x20   procedure Run()\n\
                   \x20   begin\n\
                   \x20       \"Do \"\"It\"\" Now\"();\n\
                   \x20   end;\n\
                   }\n";
        let mut parser = AlParser::new();
        let result = parser.parse(src);

        let names = collect_call_site_names(&result.tree, src);

        assert!(names.contains(r#"do "it" now"#), "got {names:?}");
    }

    #[test]
    fn calls_in_page_field_and_report_column_expressions_are_call_sites() {
        let src = "page 50100 \"Pg\"\n{\n    layout\n    {\n        area(Content)\n        {\n            field(Cost; Mgt.CalcIt(GetCost(), 1))\n            {\n                ApplicationArea = All;\n            }\n        }\n    }\n}\n\
                   reportextension 50101 \"RE\" extends \"Rep\"\n{\n    dataset\n    {\n        add(Line)\n        {\n            column(Qty; Format(GetQty(Line, 1)))\n            {\n            }\n        }\n    }\n}\n";
        let mut parser = AlParser::new();
        let result = parser.parse(src);

        let names = collect_call_site_names(&result.tree, src);

        for expected in ["calcit", "getcost", "format", "getqty"] {
            assert!(
                names.contains(expected),
                "{expected} missing from {names:?}"
            );
        }
        // Section names and field names in the head are not calls.
        for absent in ["cost", "qty", "line", "content"] {
            assert!(!names.contains(absent), "{absent} found in {names:?}");
        }
    }

    #[test]
    fn ast_name_collectors_ignore_literals_and_declaration_headers() {
        let src = r#"table 50100 "T"
{
    fields
    {
        field(1; "No. Series"; Code[20]) { }
        field(2; Amount; Decimal) { }
    }

    procedure Run()
    begin
        Rec."No. Series" := '';
        Validate(Amount);
        Message('Rec.Hidden and Phantom');
    end;
}"#;
        let mut parser = AlParser::new();
        let parsed = parser.parse(src);
        let members = collect_member_access_names(&parsed.tree, src);
        assert!(members.contains("no. series"), "{members:?}");
        assert!(!members.contains("hidden"), "{members:?}");

        let primary = collect_primary_expression_names(&parsed.tree, src);
        assert!(primary.contains("amount"), "{primary:?}");
        assert!(!primary.contains("phantom"), "{primary:?}");

        let page_src = r#"page 50101 "P"
{
    layout { area(Content) { field("No."; Rec."No.") { } } }
}"#;
        let page = parser.parse(page_src);
        let page_members = collect_member_access_names(&page.tree, page_src);
        assert!(page_members.contains("no."), "{page_members:?}");
    }

    #[test]
    fn only_the_table_field_name_is_a_contextual_declaration() {
        let text = "table 50100 Demo { fields { field(1; /* name */ Code; Code[20]) {} } }
            page 50101 Card { layout { area(Content) { field(Code; Code) {} } } }";
        let tree = AlParser::parse_quick(text).tree;
        let spans = find_variable_references(&tree, text, "Code");
        assert_eq!(spans.len(), 1, "{}", tree.root_node().to_sexp());
        assert_eq!(spans[0].start_byte, text.find("Code").unwrap());
    }

    #[test]
    fn find_variable_references_returns_each_span_once() {
        let src = r#"codeunit 50100 "T"
{
    var GlobalCounter: Integer;
    procedure A() begin GlobalCounter := GlobalCounter + 1; end;
    procedure B() begin GlobalCounter := 0; end;
}"#;
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        let refs = find_variable_references(&result.tree, src, "GlobalCounter");
        let mut spans: Vec<(usize, usize)> =
            refs.iter().map(|r| (r.start_byte, r.end_byte)).collect();
        let before = spans.len();
        spans.sort_unstable();
        spans.dedup();
        assert_eq!(
            before,
            spans.len(),
            "find_variable_references returned duplicate spans: {refs:?}"
        );
        // The declaration + three uses = four distinct spans.
        assert_eq!(
            spans.len(),
            4,
            "expected 4 distinct references, got {spans:?}"
        );
    }

    #[test]
    fn test_find_object_declaration_codeunit() {
        let src = r#"codeunit 50100 "My Codeunit"
{
    procedure DoSomething()
    begin
    end;
}"#;
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        let obj = find_object_declaration(&result.tree, src);
        assert!(obj.is_some());
        let obj = obj.unwrap();
        assert_eq!(obj.kind, "codeunit");
        assert_eq!(obj.id, Some(50100));
        assert_eq!(obj.name, "My Codeunit");
    }

    #[test]
    fn test_find_object_declaration_table() {
        let src = r#"table 50100 "My Table"
{
    fields
    {
    }
}"#;
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        let obj = find_object_declaration(&result.tree, src);
        assert!(obj.is_some());
        let obj = obj.unwrap();
        assert_eq!(obj.kind, "table");
        assert_eq!(obj.id, Some(50100));
        assert_eq!(obj.name, "My Table");
    }

    #[test]
    fn test_find_variable_references() {
        let src = r#"codeunit 50100 Test
{
    procedure DoSomething()
    var
        MyVar: Integer;
    begin
        MyVar := 42;
        Message('%1', MyVar);
    end;
}"#;
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        let refs = find_variable_references(&result.tree, src, "MyVar");
        assert!(
            refs.len() >= 2,
            "Expected at least 2 references, got {}",
            refs.len()
        );
    }

    #[test]
    fn test_find_node_at_position() {
        let src = r#"codeunit 50100 Test
{
}"#;
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        let node = find_node_at_position(
            &result.tree,
            src,
            Position {
                line: 0,
                character: 0,
            },
        );
        assert!(node.is_some());
    }

    /// Reproduces tb-003 / 0a40a392e926a846: find_node_at_position must convert
    /// the LSP UTF-16 column to a byte column before constructing the
    /// tree-sitter Point. The fixture contains a non-ASCII identifier (`Ø`) so
    /// the wrong column would land on the wrong node.
    #[test]
    fn test_find_node_at_position_utf16_after_multibyte() {
        let src = "codeunit 50100 Test\n{\n    var\n        ØreName: Text;\n}\n";
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        // UTF-16 column 8 is the start of `Ø` (after 8 leading spaces).
        let pos = Position {
            line: 3,
            character: 8,
        };
        let node = find_node_at_position(&result.tree, src, pos)
            .expect("should resolve to a node at the Ø identifier position");
        let bytes = src.as_bytes();
        let txt = std::str::from_utf8(&bytes[node.byte_range()]).unwrap_or("");
        assert!(
            txt.contains('Ø') || node.kind().contains("identifier"),
            "expected to land on the ØreName identifier, got node kind={} text={:?}",
            node.kind(),
            txt
        );
    }

    #[test]
    fn test_find_node_at_position_out_of_range() {
        let mut parser = AlParser::new();
        let result = parser.parse("codeunit 50100 Test { }");
        let pos = Position {
            line: 999,
            character: 0,
        };
        let node = find_node_at_position(&result.tree, "codeunit 50100 Test { }", pos);
        // Out-of-range position should not panic; tree-sitter clamps to nearest node
        assert!(
            node.is_some(),
            "tree-sitter returns the nearest node for out-of-range positions"
        );
    }

    #[test]
    fn test_find_object_declaration_table_with_fields() {
        let mut parser = AlParser::new();
        let source = "table 50100 \"My Table\" { fields { } }";
        let result = parser.parse(source);
        let obj = find_object_declaration(&result.tree, source);
        assert!(obj.is_some(), "Should find table declaration");
        let obj = obj.unwrap();
        assert_eq!(obj.name, "My Table");
    }

    #[test]
    fn test_find_object_declaration_empty() {
        let mut parser = AlParser::new();
        let result = parser.parse("");
        let obj = find_object_declaration(&result.tree, "");
        assert!(obj.is_none());
    }

    #[test]
    fn test_find_variable_references_not_found() {
        let mut parser = AlParser::new();
        let source = "codeunit 50100 Test { procedure DoIt() begin end; }";
        let result = parser.parse(source);
        let refs = find_variable_references(&result.tree, source, "nonExistentVar");
        assert!(refs.is_empty());
    }

    #[test]
    fn test_find_variable_references_case_insensitive() {
        let src = r#"codeunit 50100 Test
{
    procedure DoSomething()
    var
        myvar: Integer;
    begin
        MYVAR := 42;
    end;
}"#;
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        let refs = find_variable_references(&result.tree, src, "MyVar");
        assert!(
            !refs.is_empty(),
            "Expected at least 1 case-insensitive reference, got {}",
            refs.len()
        );
    }

    #[test]
    fn test_find_procedure_at_outside_proc() {
        let src = r#"codeunit 50100 Test
{
    procedure DoSomething()
    begin
    end;
}"#;
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        let info = find_procedure_at(
            &result.tree,
            src,
            Position {
                line: 0,
                character: 0,
            },
        );
        assert!(
            info.is_none(),
            "Should not find a procedure at the object declaration level"
        );
    }

    #[test]
    fn test_find_procedure_at_inside_proc() {
        let src = r#"codeunit 50100 Test
{
    procedure MyProc()
    begin
        Message('hello');
    end;
}"#;
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        let info = find_procedure_at(
            &result.tree,
            src,
            Position {
                line: 4,
                character: 8,
            },
        );
        assert!(info.is_some(), "Should find procedure at body position");
        let info = info.unwrap();
        assert_eq!(info.name, "MyProc");
    }

    #[test]
    fn test_parameter_info_display() {
        let param = ParameterInfo {
            name: "Input".to_string(),
            type_name: "Text".to_string(),
            is_var: false,
        };
        assert_eq!(format!("{}", param), "Input: Text");

        let var_param = ParameterInfo {
            name: "Output".to_string(),
            type_name: "Integer".to_string(),
            is_var: true,
        };
        assert_eq!(format!("{}", var_param), "var Output: Integer");
    }

    #[test]
    fn count_call_references_bare_call() {
        let src = r#"codeunit 50100 Test
{
    procedure Caller()
    begin
        DoSomething();
    end;

    procedure DoSomething()
    begin
    end;
}"#;
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        let count = count_call_references(&result.tree, src, "DoSomething");
        // One call site; the declaration must NOT be counted
        assert_eq!(count, 1, "Expected 1 call reference, got {}", count);
    }

    #[test]
    fn count_call_references_member_call() {
        let src = r#"codeunit 50100 Test
{
    procedure Caller()
    var
        cu: Codeunit "Other";
    begin
        cu.DoSomething();
    end;
}"#;
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        let count = count_call_references(&result.tree, src, "DoSomething");
        assert_eq!(count, 1, "Expected 1 member call reference, got {}", count);
    }

    #[test]
    fn count_call_references_field_access_not_counted() {
        // Rec.Name is a field access (member_suffix), not a call (member_call_suffix).
        // A procedure named "Name" with only field accesses should report 0 call refs.
        let src = r#"codeunit 50100 Test
{
    procedure Name()
    begin
    end;

    procedure Caller()
    begin
        x := Rec.Name;
    end;
}"#;
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        let count = count_call_references(&result.tree, src, "Name");
        assert_eq!(
            count, 0,
            "Field access Rec.Name must not count as call reference; got {}",
            count
        );
    }

    #[test]
    fn count_call_references_declaration_not_counted() {
        let src = r#"codeunit 50100 Test
{
    procedure Init()
    begin
    end;
}"#;
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        let count = count_call_references(&result.tree, src, "Init");
        assert_eq!(
            count, 0,
            "Procedure declaration must not be counted as a call; got {}",
            count
        );
    }

    #[test]
    fn count_call_references_common_name_no_false_negatives() {
        // A procedure named "Name" with multiple Rec.Name field accesses must remain
        // detectable as unreferenced — field accesses must not suppress dead code detection.
        let src = r#"codeunit 50100 Test
{
    procedure Name()
    begin
    end;

    procedure Caller()
    begin
        x := Rec.Name;
        y := Rec2.Name;
    end;
}"#;
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        let count = count_call_references(&result.tree, src, "Name");
        assert_eq!(
            count, 0,
            "Field accesses must not prevent dead code detection; got {}",
            count
        );
    }

    #[test]
    fn count_call_references_scope_call() {
        let src = r#"codeunit 50100 Test
{
    procedure Caller()
    begin
        Codeunit::Run();
    end;
}"#;
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        let count = count_call_references(&result.tree, src, "Run");
        assert_eq!(count, 1, "Expected 1 scope call reference, got {}", count);
    }

    #[test]
    fn count_call_references_case_insensitive() {
        let src = r#"codeunit 50100 Test
{
    procedure Caller()
    begin
        DOSOMETHING();
    end;

    procedure DoSomething()
    begin
    end;
}"#;
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        let count = count_call_references(&result.tree, src, "dosomething");
        assert_eq!(
            count, 1,
            "Case-insensitive call reference expected; got {}",
            count
        );
    }

    #[test]
    fn collect_call_sites_preserves_exact_call_ranges() {
        let src = r#"codeunit 50100 Test
{
    procedure Run()
    var
        Customer: Record Customer;
    begin
        Customer.FindFirst();
        Message(Customer.Name);
    end;
}"#;
        let result = AlParser::parse_quick(src);
        let calls = collect_call_sites(&result.tree, src);
        let find = calls
            .iter()
            .find(|(name, _)| name == "findfirst")
            .expect("member call should be collected");
        assert_eq!(
            &src.as_bytes()[find.1.start_byte..find.1.end_byte],
            b"FindFirst"
        );
        assert!(
            calls.iter().any(|(name, _)| name == "message"),
            "bare calls must also be collected"
        );
        assert!(
            calls.iter().all(|(name, _)| name != "name"),
            "field access must not be classified as a call"
        );
    }
}
