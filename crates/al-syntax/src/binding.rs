//! What a bare name in AL code refers to.
//!
//! The name refers to the first of these that declares it:
//!
//! 1. a member of the record of an enclosing `with` statement
//! 2. a local variable, parameter or named return value
//! 3. a member of the implicit record of a page, report data item or
//!    `TableNo` codeunit
//! 4. a global variable or procedure of the object
//! 5. a field of the table that holds the code, or a member of the object
//!    that an extension extends
//! 6. a system function or an object
//!
//! `Name(` is a call and skips variables and fields. A procedure wins over a
//! field of the same name in the same table, and `Rec.Name` follows that too.
//! The order was checked against the Microsoft compiler (18.0.43.1464): each
//! step with two declarations of one name and types that only one of them
//! accepts.
//!
//! This module reads one syntax tree. Whether a record has a member of a name
//! needs the symbols of the workspace, so the records that come before the
//! object are returned and the caller looks them up.

use std::collections::HashMap;

use tree_sitter::Node;

use crate::{node_text_clean, object_extends_target, IdentifierText};

/// Where a bare name finds its declaration, nearest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reach {
    With,
    Local,
    ImplicitRecord,
    Object,
    OwnField,
}

/// Record methods that take field names, and whether every argument is one.
const FIELD_ARGUMENTS: &[(&str, bool)] = &[
    ("AddLoadFields", true),
    ("AreFieldsLoaded", true),
    ("CalcFields", true),
    ("CalcSums", true),
    ("CopyFilter", false),
    ("FieldActive", false),
    ("FieldCaption", false),
    ("FieldError", false),
    ("FieldName", false),
    ("FieldNo", false),
    ("GetAscending", false),
    ("GetFilter", false),
    ("GetRangeMax", false),
    ("GetRangeMin", false),
    ("LoadFields", true),
    ("ModifyAll", false),
    ("Relation", false),
    ("SetAscending", false),
    ("SetAutoCalcFields", true),
    ("SetCurrentKey", true),
    ("SetFilter", false),
    ("SetLoadFields", true),
    ("SetRange", false),
    ("TestField", false),
    ("Validate", false),
];

/// The same binding rule applies while a field name is only partially
/// typed and the call has no expression node yet.
pub fn takes_field_argument(method: &str, index: u32) -> bool {
    FIELD_ARGUMENTS
        .iter()
        .any(|(name, every)| method.is_identifier(name) && (index == 0 || *every))
}

/// Properties whose value is an expression that can call a procedure. The
/// compiler takes one in `Visible` and `Enabled` of an action and a part, and
/// refuses it in those of a field. The other properties take literals.
const EXPRESSION_PROPERTIES: [&str; 5] = [
    "AutoFormatExpression",
    "CaptionClass",
    "DataCaptionExpression",
    "Enabled",
    "Visible",
];

/// Variables that the system declares.
const SYSTEM_VARIABLES: [&str; 5] = ["Rec", "xRec", "this", "CurrPage", "CurrReport"];

/// Methods without required arguments that change rows and so raise events. In
/// a table they work on the table itself when it declares no other meaning.
const ROW_METHODS: [&str; 4] = ["Insert", "Modify", "Delete", "DeleteAll"];

pub fn ancestors<'a>(node: Node<'a>) -> impl Iterator<Item = Node<'a>> {
    std::iter::successors(node.parent(), |n| n.parent())
}

/// The record expression of each `with` statement whose body holds `node`,
/// innermost first.
pub fn with_records<'a>(node: Node<'a>) -> impl Iterator<Item = Node<'a>> {
    ancestors(node)
        .filter(|n| n.kind() == "with_statement")
        .filter_map(|with| with.child_by_field_name("value"))
        .filter(move |value| value.end_byte() < node.end_byte())
}

/// Whether `object` declares or extends a table.
pub fn is_table(object: Node) -> bool {
    object
        .child_by_field_name("kind")
        .is_some_and(|kind| matches!(kind.kind(), "kw_table" | "kw_tableextension"))
}

/// The name of the table that `object` declares or extends.
pub fn table_name(object: Node, source: &[u8]) -> Option<String> {
    object_extends_target(object, source)
        .or_else(|| node_text_clean(object.child_by_field_name("name")?, source))
}

/// A node that spells a name. `Report` and `Text` are keywords that can also
/// name a variable.
pub fn is_name_node(node: Node) -> bool {
    matches!(
        node.kind(),
        "identifier"
            | "quoted_identifier"
            | "name"
            | "name_or_keyword"
            | "object_keyword"
            | "type_keyword"
            | "metadata_keyword"
            | "property_keyword"
            | "keyword"
    )
}

/// An occurrence that may bind to a declared name. The grammar also
/// classifies legitimate identifiers like `Value` and `OutStream` as
/// keywords. Only a name slot or an expression makes those a candidate:
/// the two occurrences in `OutStream: OutStream` have different roles.
pub fn is_identifier_occurrence(node: Node) -> bool {
    match node.kind() {
        "identifier" | "quoted_identifier" | "name" | "name_or_keyword" => true,
        "object_keyword" | "type_keyword" | "metadata_keyword" | "property_keyword" | "keyword"
        | "kw_function" => node.parent().is_some_and(|parent| {
            matches!(parent.kind(), "name_or_keyword" | "primary_expression")
                && parent.byte_range() == node.byte_range()
        }),
        _ => false,
    }
}

/// A missing property terminator can leave a field in a recovery block
/// without an object_section. Its field keyword still precedes the header.
pub fn is_field_header(node: tree_sitter::Node, source: &[u8]) -> bool {
    if node.kind() != "parenthesized_block" {
        return false;
    }
    let mut before = node.prev_named_sibling();
    while let Some(previous) = before {
        if !previous.is_extra() {
            return previous
                .utf8_text(source)
                .is_ok_and(|word| word.eq_ignore_ascii_case("field"));
        }
        before = previous.prev_named_sibling();
    }
    false
}

/// A field header is a flat token list. Contextual names such as Code
/// and Value have no name wrapper there, unlike the member in D.Code.
pub fn is_reference_name(node: Node, source: &[u8]) -> bool {
    if is_identifier_occurrence(node) {
        return true;
    }
    if !is_name_node(node) && node.kind() != "control_keyword" {
        return false;
    }
    // A qualified section source (e.g. Rec.Code) also has flat tokens.
    // Only its member is a reference, never the control name or a type.
    if node
        .parent()
        .filter(|n| n.kind() == "parenthesized_block")
        .and_then(|head| head.parent())
        .and_then(|section| section_source(section, source))
        .is_some_and(|s| s.receiver.is_some() && s.member == node)
    {
        return true;
    }
    let Some(head) = node.parent().filter(|&n| is_field_header(n, source)) else {
        return false;
    };
    if !ancestors(head)
        .find(|n| n.kind() == "object_declaration")
        .is_some_and(is_table)
    {
        return false;
    }
    let mut cursor = head.walk();
    let mut parts = head.named_children(&mut cursor).filter(|n| !n.is_extra());
    parts.next().is_some_and(|n| n.kind() == "integer")
        && parts.next().is_some_and(|n| n.kind() == "semicolon")
        && parts.next() == Some(node)
        && parts.next().is_some_and(|n| n.kind() == "semicolon")
}

/// The widest name node with the span of `node`.
pub fn outermost_name(mut node: Node) -> Node {
    while let Some(parent) = node.parent() {
        if !is_name_node(parent) || parent.byte_range() != node.byte_range() {
            break;
        }
        node = parent;
    }
    node
}

/// Whether `node` is in the statements of a procedure or trigger.
pub fn in_code(node: Node) -> bool {
    ancestors(node).any(|n| n.kind() == "begin_end_block")
}

/// True when `node` is the member name after `.` or `::`, as in `Customer.Name`.
/// `count_call_references` in navigation.rs matches the same node kinds. An
/// identifier can sit inside a `name` node, so check that parent too.
pub fn is_member_access(node: Node) -> bool {
    let name = match node.parent() {
        Some(parent) if parent.kind() == "name" => parent,
        _ => node,
    };
    name.parent().is_some_and(|parent| {
        matches!(
            parent.kind(),
            "member_suffix" | "member_call_suffix" | "scope_suffix" | "scope_call_suffix"
        ) && parent.child_by_field_name("member") == Some(name)
    })
}

/// The token before `node` in a flat list of tokens, when it is `.` or `::`.
fn access_before<'a>(node: Node<'a>, source: &[u8]) -> Option<Node<'a>> {
    std::iter::successors(node.prev_sibling(), |n| n.prev_sibling())
        .find(|n| n.kind() != "comment")
        .filter(|before| matches!(before.utf8_text(source), Ok("." | "::")))
}

/// The first argument of a page section names a control, action, or
/// extension anchor. Only the expression after `;` can read a record field.
pub fn is_page_control_name(node: Node) -> bool {
    let Some(head) = node.parent().filter(|n| n.kind() == "parenthesized_block") else {
        return false;
    };
    if !head.parent().is_some_and(|n| n.kind() == "object_section") {
        return false;
    }
    let mut cursor = head.walk();
    if head.named_children(&mut cursor).find(|n| !n.is_extra()) != Some(node) {
        return false;
    }
    ancestors(head)
        .find(|n| n.kind() == "object_declaration")
        .and_then(|n| n.child_by_field_name("kind"))
        .is_some_and(|n| {
            matches!(
                n.kind(),
                "kw_page" | "kw_pageextension" | "kw_pagecustomization"
            )
        })
}

/// Whether `node` is a use that AL looks up from the code around it, and
/// not a declaration, a type or a member after `.` or `::`.
pub fn is_bare_use(node: Node, source: &[u8]) -> bool {
    if is_member_access(node) || is_page_control_name(node) {
        return false;
    }
    let Some(parent) = node.parent() else {
        return false;
    };
    match parent.kind() {
        "primary_expression" => true,
        "for_statement" | "foreach_statement" => {
            parent.child_by_field_name("iterator") == Some(node)
        }
        // An index or a property value is a flat list of tokens.
        "bracketed_block" | "parenthesized_block" | "braced_block" | "property_assignment" => {
            access_before(node, source).is_none()
                && parent.child_by_field_name("name") != Some(node)
        }
        _ => false,
    }
}

/// A comment may separate the name, punctuation and arguments of a call.
pub fn next_non_comment(node: Node<'_>) -> Option<Node<'_>> {
    std::iter::successors(node.next_sibling(), |n| n.next_sibling()).find(|n| n.kind() != "comment")
}

/// Whether the name is followed by an argument list.
pub fn is_call(node: Node) -> bool {
    let callee = match node.parent() {
        Some(parent) if parent.kind() == "primary_expression" => parent,
        _ => node,
    };
    next_non_comment(callee)
        .is_some_and(|next| matches!(next.kind(), "call_suffix" | "parenthesized_block"))
}

/// Values of AL's ObsoleteState property. An omitted property or No
/// leaves the declaration current.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ObsoleteState {
    Pending,
    Removed,
    /// Set while a table or field moves to another extension.
    Moved,
    PendingMove,
    Unknown,
}

impl ObsoleteState {
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        if value.eq_ignore_ascii_case("No") {
            None
        } else if value.eq_ignore_ascii_case("Pending") {
            Some(Self::Pending)
        } else if value.eq_ignore_ascii_case("Removed") {
            Some(Self::Removed)
        } else if value.eq_ignore_ascii_case("Moved") {
            Some(Self::Moved)
        } else if value.eq_ignore_ascii_case("PendingMove") {
            Some(Self::PendingMove)
        } else {
            Some(Self::Unknown)
        }
    }

    pub fn on(declaration: Node, source: &[u8]) -> Option<Self> {
        let value = property_assignment(declaration, source, "ObsoleteState")?
            .child_by_field_name("value")?
            .utf8_text(source)
            .ok()?;
        Self::parse(value)
    }

    pub fn is_unavailable(self) -> bool {
        matches!(self, Self::Removed | Self::Moved)
    }
}

/// Only the declaration's own property block. Enum values expose this
/// block as an unnamed child.
pub fn property_body(declaration: Node<'_>) -> Option<Node<'_>> {
    declaration.child_by_field_name("body").or_else(|| {
        if declaration.kind() != "enum_value_declaration" {
            return None;
        }
        let mut cursor = declaration.walk();
        let body = declaration
            .named_children(&mut cursor)
            .find(|n| n.kind() == "object_body");
        body
    })
}

/// A property immediately inside an object or section, excluding nested bodies.
pub fn property_assignment<'a>(
    object: Node<'a>,
    source: &[u8],
    property: &str,
) -> Option<Node<'a>> {
    let body = property_body(object)?;
    let mut cursor = body.walk();
    let assignment = body
        .children(&mut cursor)
        .filter(|child| child.kind() == "property_assignment")
        .find(|child| {
            child
                .child_by_field_name("name")
                .and_then(|name| name.utf8_text(source).ok())
                .is_some_and(|name| name.is_identifier(property))
        });
    assignment
}

/// The object name in a property of `object`, as `Customer` in
/// `SourceTable = Customer;`.
pub fn object_property(object: Node, source: &[u8], property: &str) -> Option<String> {
    let value = property_assignment(object, source, property)?
        .child_by_field_name("value")?
        .utf8_text(source)
        .ok()?;
    let value = value.trim().trim_matches('\'');
    // Keep source spelling until the resolver distinguishes a quoted
    // literal dot from a namespace separator.
    if property.eq_ignore_ascii_case("SourceTable") && value.contains('.') {
        return Some(value.to_owned());
    }
    let table = crate::clean_identifier(value);
    (!table.is_empty()).then_some(table)
}

/// The call that takes the name at `node` as a field name, as `SetRange` in
/// `Entry.SetRange(Amount, 0)`. AL looks such a name up in the record, past
/// any variable or procedure of that name. The caller still has to check that
/// the receiver is a record.
pub struct FieldArgument<'a> {
    /// The name of the method.
    method: String,
    /// The `member_call_suffix` or `call_suffix` node of the call.
    call: Node<'a>,
}

impl<'a> FieldArgument<'a> {
    /// The expression before `.SetRange`. `None` for a bare `SetRange(Amount)`.
    pub fn receiver_text(&self, source: &'a [u8]) -> Option<&'a str> {
        if self.call.kind() == "call_suffix" {
            return None;
        }
        let start = self.call.parent()?.start_byte();
        std::str::from_utf8(source.get(start..self.call.start_byte())?).ok()
    }
}

pub fn field_argument<'a>(node: Node<'a>, source: &[u8]) -> Option<FieldArgument<'a>> {
    // name -> primary -> postfix -> unary -> expression -> expression_list
    let mut argument = node;
    while argument.kind() != "expression" {
        argument = argument.parent()?;
        if argument.byte_range() != node.byte_range() {
            return None;
        }
    }
    let list = argument.parent()?;
    if list.kind() != "expression_list" {
        return None;
    }
    let call = list.parent()?.parent()?;
    let first = list.child(0)? == argument;
    let method = match call.kind() {
        "member_call_suffix" => call.child_by_field_name("member")?,
        "call_suffix" => call.prev_named_sibling()?,
        _ => return None,
    };
    let method = node_text_clean(method, source)?;
    takes_field_argument(&method, u32::from(!first)).then_some(FieldArgument { method, call })
}

/// A record whose members a bare name finds without naming the record.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum RecordScope {
    /// The record expression of an enclosing `with` statement.
    With(String),
    /// A table: the `SourceTable` of a page, the table of a data item or the
    /// `TableNo` of a codeunit.
    Table(String),
    /// The `SourceTable` of the named page, which a page extension extends.
    SourceTableOf(String),
    /// The table or page an extension extends. Its members come after those
    /// of the extension.
    Base(String),
}

/// The records whose fields the code at `node` reaches without a record
/// variable, nearest first. Empty in a table, whose own fields come after
/// its globals.
pub fn implicit_records(node: Node, source: &[u8]) -> Vec<RecordScope> {
    let mut records = Vec::new();
    let mut trigger = None;
    let chain = std::iter::once(node).chain(ancestors(node));
    for ancestor in chain {
        match ancestor.kind() {
            "trigger_declaration" => {
                trigger = ancestor
                    .child_by_field_name("name")
                    .and_then(|name| node_text_clean(name, source));
            }
            "object_section" => {
                records.extend(dataitem_table(ancestor, source).map(RecordScope::Table));
            }
            "object_declaration" => {
                let kind = ancestor.child_by_field_name("kind").map(|kind| kind.kind());
                let table =
                    |property| object_property(ancestor, source, property).map(RecordScope::Table);
                match kind {
                    Some("kw_table" | "kw_tableextension") => return Vec::new(),
                    Some("kw_codeunit") => {
                        if trigger
                            .as_deref()
                            .is_some_and(|name| name.is_identifier("OnRun"))
                        {
                            records.extend(table("TableNo"));
                        }
                    }
                    Some("kw_pageextension") => {
                        records.extend(
                            extended_object(ancestor, source).map(RecordScope::SourceTableOf),
                        );
                    }
                    _ => records.extend(table("SourceTable")),
                }
            }
            _ => {}
        }
    }
    records
}

/// The name of the object that an extension extends, without its namespace.
fn extended_object(extension: Node, source: &[u8]) -> Option<String> {
    object_extends_target(extension, source)
}

/// The declaration name and referenced table in `dataitem(Name; Table)`.
/// Keep the final component of a namespace-qualified table reference.
pub(crate) fn dataitem_declaration<'a>(
    section: Node<'a>,
    source: &[u8],
) -> Option<(Node<'a>, String)> {
    if !section_keyword(section, source)?.is_identifier("dataitem") {
        return None;
    }
    let head = section_head(section)?;
    let mut cursor = head.walk();
    let mut tokens = head
        .named_children(&mut cursor)
        .filter(|child| !child.is_extra());
    let name = tokens.next()?;
    if name.kind() == "semicolon" || tokens.next()?.kind() != "semicolon" {
        return None;
    }
    let table = tokens.last()?;
    Some((name, node_text_clean(table, source)?))
}

/// The source of a page field, dataset column or filter. These headers
/// are flat token lists, even for a qualified name with comments or line
/// breaks. A computed expression has no single source field.
pub struct SectionSource<'tree> {
    pub receiver: Option<Node<'tree>>,
    pub member: Node<'tree>,
}

pub fn section_source<'tree>(section: Node<'tree>, source: &[u8]) -> Option<SectionSource<'tree>> {
    if section.kind() != "object_section" {
        return None;
    }
    let keyword = section_keyword(section, source)?;
    if !["field", "column", "filter"]
        .iter()
        .any(|name| keyword.is_identifier(name))
    {
        return None;
    }
    let head = section_head(section)?;
    let mut cursor = head.walk();
    let mut args = head.named_children(&mut cursor).filter(|n| !n.is_extra());
    let name = |n: Node| is_name_node(n) || n.kind() == "control_keyword";
    if head.has_error() || !name(args.next()?) || args.next()?.kind() != "semicolon" {
        return None;
    }
    let first = args.next()?;
    if !name(first) {
        return None;
    }
    let Some(dot) = args.next() else {
        return Some(SectionSource {
            receiver: None,
            member: first,
        });
    };
    let member = args.next()?;
    if dot.utf8_text(source) != Ok(".") || !name(member) || args.next().is_some() {
        return None;
    }
    Some(SectionSource {
        receiver: Some(first),
        member,
    })
}

/// The two identifier positions in a dataset column or query filter.
/// The exported name and the source field can have the same spelling.
pub enum DataItemBinding {
    Name,
    Source { table: String },
}

/// Only a single bare identifier in the second argument is an implicit
/// field here. Calls, qualified expressions and literals use normal binding.
pub fn dataitem_binding(node: Node, source: &[u8]) -> Option<DataItemBinding> {
    // Section headers are flat token lists. Reject names in expressions
    // before walking their ancestors on each hover or reference lookup.
    let name = node;
    let head = name.parent()?;
    if head.kind() != "parenthesized_block" || !is_name_node(name) {
        return None;
    }
    let section = head.parent()?;
    if section.kind() != "object_section" {
        return None;
    }
    let keyword = section_keyword(section, source)?;
    if !keyword.is_identifier("column") && !keyword.is_identifier("filter") {
        return None;
    }
    let mut cursor = head.walk();
    let mut args = head
        .named_children(&mut cursor)
        .filter(|child| !child.is_extra());
    if args.next()? == name {
        return Some(DataItemBinding::Name);
    }
    if args.next()?.kind() != "semicolon" || args.next()? != name || args.next().is_some() {
        return None;
    }
    let table = ancestors(section)
        .filter(|n| n.kind() == "object_section")
        .find_map(|n| dataitem_table(n, source))?;
    Some(DataItemBinding::Source { table })
}

fn dataitem_table(section: Node, source: &[u8]) -> Option<String> {
    dataitem_declaration(section, source).map(|(_, table)| table)
}

fn section_keyword<'s>(section: Node, source: &'s [u8]) -> Option<&'s str> {
    section.child(0)?.utf8_text(source).ok()
}

fn section_head(section: Node) -> Option<Node> {
    let mut cursor = section.walk();
    let head = section
        .children(&mut cursor)
        .find(|child| child.kind() == "parenthesized_block");
    head
}

fn after_first_semicolon(head: Node) -> Vec<Node> {
    let mut cursor = head.walk();
    head.children(&mut cursor)
        .skip_while(|child| child.kind() != "semicolon")
        .skip(1)
        .collect()
}

/// A use of a name that calls a procedure when the name finds one: a name
/// without an argument list in code or in an expression of a section head,
/// or any name in an expression property such as `CaptionClass`.
///
/// Calls with an argument list in code and section heads are not returned.
/// [`crate::collect_call_sites`] returns those.
#[derive(Debug)]
pub struct ImplicitCall<'a> {
    /// The node of the name.
    pub node: Node<'a>,
    /// The name without quotes.
    pub name: String,
    pub target: CallTarget<'a>,
}

/// Where the name of an [`ImplicitCall`] is looked up.
#[derive(Debug)]
pub enum CallTarget<'a> {
    /// `Receiver.Name`. `None` when the receiver is a chain or another
    /// expression that is more than a name.
    Member(Option<Node<'a>>),
    /// A bare name.
    Bare {
        /// The records that come before the object, or after it for
        /// [`RecordScope::Base`], nearest first. Empty for `Modify;` in a
        /// table, which works on the table itself.
        records: Vec<RecordScope>,
        /// Whether the object declares a procedure that the name calls when
        /// no record has a member of that name.
        own: bool,
    },
}

/// The implicit calls of one procedure or trigger, or of the expressions
/// outside them.
#[derive(Debug)]
pub struct DeclarationCalls<'a> {
    /// `None` for the section heads and properties of the object.
    pub declaration: Option<Node<'a>>,
    /// What [`implicit_records`] returns for the declaration or the object.
    pub records: Vec<RecordScope>,
    pub calls: Vec<ImplicitCall<'a>>,
}

/// The declarations of one object that decide what a bare name in it is.
pub struct ObjectNames<'a> {
    object: Node<'a>,
    kind: &'static str,
    source: &'a [u8],
    /// Key of each procedure, and whether it can be called without arguments.
    procedures: HashMap<String, bool>,
    /// Key of each global variable, and whether it is a record.
    globals: HashMap<String, bool>,
    records: Vec<RecordScope>,
    base: Option<RecordScope>,
}

impl<'a> ObjectNames<'a> {
    pub fn new(object: Node<'a>, source: &'a str) -> Self {
        let source = source.as_bytes();
        let mut procedures = HashMap::new();
        let mut globals = HashMap::new();
        if let Some(body) = object.child_by_field_name("body") {
            let mut cursor = body.walk();
            for child in body.children(&mut cursor) {
                match child.kind() {
                    "procedure_declaration" => {
                        if let Some(name) = name_key(child.child_by_field_name("name"), source) {
                            *procedures.entry(name).or_insert(false) |= !has_parameters(child);
                        }
                    }
                    "object_var_section" | "variable_declaration" => {
                        variable_names(child, source, &mut globals);
                    }
                    _ => {}
                }
            }
        }
        let kind = object
            .child_by_field_name("kind")
            .map_or("", |kind| kind.kind());
        Self {
            object,
            kind,
            source,
            procedures,
            globals,
            records: implicit_records(object, source),
            base: matches!(kind, "kw_tableextension" | "kw_pageextension")
                .then(|| extended_object(object, source))
                .flatten()
                .map(RecordScope::Base),
        }
    }

    /// Every implicit call in the object.
    pub fn in_object(&self) -> Vec<DeclarationCalls<'a>> {
        let mut found = vec![DeclarationCalls {
            declaration: None,
            records: self.records.clone(),
            calls: self.in_heads(),
        }];
        let mut cursor = self.object.walk();
        let mut stack = vec![self.object];
        while let Some(node) = stack.pop() {
            if matches!(node.kind(), "procedure_declaration" | "trigger_declaration") {
                found.push(DeclarationCalls {
                    declaration: Some(node),
                    records: self.records_at(node),
                    calls: self.in_declaration(node),
                });
            } else {
                stack.extend(node.children(&mut cursor));
            }
        }
        found
    }

    /// [`implicit_records`] without a walk where the object alone decides.
    fn records_at(&self, node: Node<'a>) -> Vec<RecordScope> {
        match self.kind {
            "kw_codeunit" | "kw_report" | "kw_reportextension" => {
                implicit_records(node, self.source)
            }
            _ => self.records.clone(),
        }
    }

    /// The implicit calls in the statements of `declaration`, a procedure or
    /// trigger of the object.
    pub fn in_declaration(&self, declaration: Node<'a>) -> Vec<ImplicitCall<'a>> {
        let mut locals = HashMap::new();
        variable_names(declaration, self.source, &mut locals);
        if let Some(name) = name_key(declaration.child_by_field_name("return_var"), self.source) {
            locals.insert(name, false);
        }
        let mut scope = Scope {
            names: self,
            locals,
            records: self.records_at(declaration),
            with: Vec::new(),
            calls: Vec::new(),
        };
        let mut cursor = declaration.walk();
        for child in declaration.children(&mut cursor) {
            if child.kind() == "begin_end_block" {
                scope.code(child);
            }
        }
        scope.calls
    }

    /// The implicit calls in the expressions outside procedures: the source
    /// expression of a page field and a report column, and the properties
    /// that take an expression.
    pub fn in_heads(&self) -> Vec<ImplicitCall<'a>> {
        let expression_section = match self.kind {
            "kw_page" | "kw_pageextension" => ["field", "field"],
            "kw_report" | "kw_reportextension" => ["column", "field"],
            _ => ["", ""],
        };
        let mut calls = Vec::new();
        let mut cursor = self.object.walk();
        let mut stack = vec![self.object];
        while let Some(node) = stack.pop() {
            match node.kind() {
                "procedure_declaration" | "trigger_declaration" | "object_var_section" => continue,
                "object_section"
                    if section_keyword(node, self.source).is_some_and(|keyword| {
                        expression_section
                            .iter()
                            .any(|section| keyword.eq_ignore_ascii_case(section))
                    }) =>
                {
                    if let Some(head) = section_head(node) {
                        calls.extend(self.in_tokens(&after_first_semicolon(head), false));
                    }
                }
                "property_assignment" => {
                    let name = node
                        .child_by_field_name("name")
                        .and_then(|name| name.utf8_text(self.source).ok());
                    if name.is_some_and(|name| {
                        EXPRESSION_PROPERTIES
                            .iter()
                            .any(|property| name.eq_ignore_ascii_case(property))
                    }) {
                        let value: Vec<_> = node.children(&mut cursor).skip(2).collect();
                        calls.extend(self.in_tokens(&value, true));
                    }
                    continue;
                }
                _ => {}
            }
            stack.extend(node.children(&mut cursor));
        }
        calls
    }

    /// The calls in a flat list of tokens outside the procedures. `explicit`
    /// also returns the names that an argument list follows.
    fn in_tokens(&self, tokens: &[Node<'a>], explicit: bool) -> Vec<ImplicitCall<'a>> {
        let Some(first) = tokens.first() else {
            return Vec::new();
        };
        let mut scope = Scope {
            names: self,
            locals: HashMap::new(),
            records: self.records_at(*first),
            with: Vec::new(),
            calls: Vec::new(),
        };
        scope.tokens(tokens, None, explicit);
        scope.calls
    }
}

/// A walk over the code of one declaration, which collects its calls.
///
/// `Node::parent` and the sibling functions of tree-sitter search from the
/// root of the tree, so the walk hands down what a node needs to know about
/// the nodes around it.
struct Scope<'a, 'n> {
    names: &'n ObjectNames<'a>,
    locals: HashMap<String, bool>,
    records: Vec<RecordScope>,
    /// The records of the `with` statements around the node, outermost first.
    with: Vec<String>,
    calls: Vec<ImplicitCall<'a>>,
}

impl<'a> Scope<'a, '_> {
    /// Collects the calls under `root`. Every node keeps the number of `with`
    /// statements around it and whether it is the target of an assignment.
    fn code(&mut self, root: Node<'a>) {
        let source = self.names.source;
        let mut cursor = root.walk();
        let mut stack = vec![(root, 0, false)];
        while let Some((node, with, assigned)) = stack.pop() {
            self.with.truncate(with);
            let first = stack.len();
            stack.extend(
                node.children(&mut cursor)
                    .filter(Node::is_named)
                    .map(|child| (child, with, false)),
            );
            match node.kind() {
                "with_statement" => {
                    let body = node.child_by_field_name("body");
                    let record = node
                        .child_by_field_name("value")
                        .and_then(|value| value.utf8_text(source).ok());
                    if let (Some(body), Some(record)) = (body, record) {
                        // The body goes last on the stack and is read before
                        // another `with` statement replaces the record.
                        stack.retain(|(child, ..)| *child != body);
                        self.with.push(record.to_string());
                        stack.push((body, with + 1, false));
                    }
                }
                "expression" => {
                    if stack.get(first + 1).is_some_and(|(operator, ..)| {
                        matches!(
                            operator.utf8_text(source),
                            Ok(":=" | "+=" | "-=" | "*=" | "/=")
                        )
                    }) {
                        stack[first].2 = true;
                    }
                }
                "unary_expression" => {
                    if let [(postfix, ..)] = &mut stack[first..] {
                        if postfix.kind() == "postfix_expression" {
                            stack[first].2 = assigned;
                        }
                    }
                }
                "postfix_expression" => {
                    let parts: Vec<_> = stack[first..].iter().map(|(part, ..)| *part).collect();
                    self.postfix(&parts, assigned);
                }
                // An index and a set are flat lists of tokens.
                "bracketed_block" | "parenthesized_block" => {
                    stack.truncate(first);
                    let tokens: Vec<_> = node.children(&mut cursor).collect();
                    self.tokens(&tokens, None, false);
                }
                _ => {}
            }
        }
    }

    /// The calls in `Receiver.Member.Member`, whose parts are `parts`. The
    /// last part of an assignment target is a variable or field.
    fn postfix(&mut self, parts: &[Node<'a>], assigned: bool) {
        for (index, part) in parts.iter().enumerate() {
            let next = parts.get(index + 1);
            if assigned && next.is_none() {
                return;
            }
            match part.kind() {
                "primary_expression" => {
                    let Some(name) = part.child(0).filter(|name| is_name_node(*name)) else {
                        continue;
                    };
                    match next.map_or("", Node::kind) {
                        "call_suffix" => {}
                        next => {
                            self.bare(name, matches!(next, "scope_suffix" | "scope_call_suffix"))
                        }
                    }
                }
                "member_suffix" => {
                    let receiver = index
                        .checked_sub(1)
                        .map(|before| parts[before])
                        .filter(|before| before.kind() == "primary_expression")
                        .and_then(|primary| primary.child(0))
                        .filter(|name| is_name_node(*name));
                    if let Some(name) = part.child_by_field_name("member") {
                        self.member(name, receiver);
                    }
                }
                _ => {}
            }
        }
    }

    /// The calls in a flat list of tokens, which `after` follows.
    fn tokens(&mut self, tokens: &[Node<'a>], after: Option<Node<'a>>, explicit: bool) {
        let source = self.names.source;
        let text = |index: Option<usize>| {
            index
                .and_then(|index| tokens.get(index))
                .and_then(|token| token.utf8_text(source).ok())
        };
        for (index, &token) in tokens.iter().enumerate() {
            let next = tokens.get(index + 1).copied().or(after);
            if matches!(
                token.kind(),
                "parenthesized_block" | "bracketed_block" | "qualified_name"
            ) {
                let mut cursor = token.walk();
                let inner: Vec<_> = token.children(&mut cursor).collect();
                // `Rec.GetText` in a property value is a `qualified_name`.
                let after = next.filter(|_| token.kind() == "qualified_name");
                self.tokens(&inner, after, explicit);
                continue;
            }
            if !is_name_node(token) {
                continue;
            }
            let called = next.is_some_and(|next| next.kind() == "parenthesized_block");
            if called && !explicit {
                continue;
            }
            match text(index.checked_sub(1)) {
                Some("::") => {}
                Some(".") => {
                    let receiver = index
                        .checked_sub(2)
                        .filter(|before| is_name_node(tokens[*before]))
                        .filter(|before| !matches!(text(before.checked_sub(1)), Some("." | "::")))
                        .map(|before| tokens[before]);
                    self.member(token, receiver);
                }
                _ if called && self.has_parameters(token) => {
                    self.calls
                        .extend(node_text_clean(token, source).map(|name| ImplicitCall {
                            node: token,
                            name,
                            target: CallTarget::Bare {
                                records: Vec::new(),
                                own: true,
                            },
                        }));
                }
                _ => {
                    let scoped = next.is_some_and(|next| next.utf8_text(source) == Ok("::"));
                    self.bare(token, scoped);
                }
            }
        }
    }

    /// Whether the procedures that `name` names all have parameters.
    fn has_parameters(&self, name: Node<'a>) -> bool {
        name_key(Some(name), self.names.source)
            .is_some_and(|name| self.names.procedures.get(&name) == Some(&false))
    }

    fn member(&mut self, node: Node<'a>, receiver: Option<Node<'a>>) {
        let Some(name) = node_text_clean(node, self.names.source) else {
            return;
        };
        self.calls.push(ImplicitCall {
            node,
            name,
            target: CallTarget::Member(receiver),
        });
    }

    /// `scoped` says that `::` follows, as in `Color::Red`. The name is then
    /// an enum, an option or an object unless the object has a procedure of
    /// that name.
    fn bare(&mut self, node: Node<'a>, scoped: bool) {
        let names = self.names;
        let has_records = !self.with.is_empty() || !self.records.is_empty() || names.base.is_some();
        let in_table = names.kind == "kw_table";
        if names.procedures.is_empty() && !has_records && !in_table {
            return;
        }
        let Some(name) = node_text_clean(node, names.source) else {
            return;
        };
        let key = name.identifier_key();
        let declared = names.procedures.get(&key) == Some(&true);
        let changes_row = !declared
            && !has_records
            && in_table
            && !names.globals.contains_key(&key)
            && ROW_METHODS.iter().any(|method| name.is_identifier(method));
        if !declared && (scoped || !(has_records || changes_row)) {
            return;
        }
        let local = self.locals.contains_key(&key);
        if local && self.with.is_empty() {
            return;
        }
        let system = SYSTEM_VARIABLES
            .iter()
            .any(|variable| name.is_identifier(variable));
        if (system && !declared) || self.is_field_argument(node) {
            return;
        }
        let mut records: Vec<RecordScope> = self
            .with
            .iter()
            .rev()
            .map(|record| RecordScope::With(record.clone()))
            .collect();
        let mut own = false;
        if !local {
            records.extend(self.records.iter().cloned());
            if !names.globals.contains_key(&key) {
                own = declared;
                if !own {
                    records.extend(names.base.clone());
                }
            }
        }
        if own || !records.is_empty() || changes_row {
            self.calls.push(ImplicitCall {
                node,
                name,
                target: CallTarget::Bare { records, own },
            });
        }
    }

    /// Whether the name at `node` names a field of the record that the call
    /// around it works on. A receiver that is declared as another type has a
    /// method of its own there, so its argument is an ordinary expression.
    fn is_field_argument(&self, node: Node<'a>) -> bool {
        let source = self.names.source;
        let Some(argument) = field_argument(node, source) else {
            return false;
        };
        let Some(receiver) = argument.receiver_text(source) else {
            // `SetRange(Amount)` works on the implicit record.
            let method = argument.method.identifier_key();
            return !self.names.procedures.contains_key(&method);
        };
        let receiver = crate::clean_identifier(receiver).identifier_key();
        let declared = self
            .locals
            .get(&receiver)
            .or_else(|| self.names.globals.get(&receiver));
        declared.copied().unwrap_or(true)
    }
}

fn name_key(node: Option<Node>, source: &[u8]) -> Option<String> {
    node_text_clean(node?, source).map(|name| name.identifier_key())
}

fn has_parameters(procedure: Node) -> bool {
    let Some(list) = procedure.child_by_field_name("parameters") else {
        return false;
    };
    let mut cursor = list.walk();
    let found = list
        .children(&mut cursor)
        .any(|child| child.kind() == "parameter");
    found
}

/// Adds the key of every variable, label and parameter that `container`
/// declares, and whether it is a record.
fn variable_names(container: Node, source: &[u8], names: &mut HashMap<String, bool>) {
    let mut cursor = container.walk();
    for child in container.children(&mut cursor) {
        match child.kind() {
            "var_section"
            | "parameter_list"
            | "variable_declaration"
            | "object_variable_declaration" => variable_names(child, source, names),
            "regular_variable_declaration" | "label_declaration" | "parameter" => {
                let is_record = child
                    .child_by_field_name("type")
                    .and_then(|ty| ty.utf8_text(source).ok())
                    .and_then(|ty| ty.split_whitespace().next())
                    .is_some_and(|ty| ty.eq_ignore_ascii_case("record"));
                let mut inner = child.walk();
                for name in child.children_by_field_name("name", &mut inner) {
                    if let Some(name) = name_key(Some(name), source) {
                        names.insert(name, is_record);
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
