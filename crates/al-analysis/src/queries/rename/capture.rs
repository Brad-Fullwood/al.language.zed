//! Refuses a rename that would change what a name refers to.
//!
//! A bare name in AL code refers to the first of these that declares it:
//!
//! 1. a member of the record of an enclosing `with` statement
//! 2. a local variable, parameter or named return value
//! 3. a member of the implicit record of a page, report data item or
//!    `TableNo` codeunit
//! 4. a global variable or procedure of the object
//! 5. a field of the table that holds the code
//! 6. a system function or an object
//!
//! `Name(` is a call and skips variables and fields. The order was checked
//! against the Microsoft compiler (18.0.43.1464): each step with two
//! declarations of one name and types that only one of them accepts.
//!
//! A rename changes a meaning in two ways. A use that the rename edits can
//! meet a nearer declaration of the new name, and a use that the rename leaves
//! alone can meet the renamed declaration. The code compiles in both cases
//! when the types agree, so the rename is refused and names the use.

use url::Url;

use super::{is_member_access, BindKey, RenameError};
use crate::queries::{Position, Range};
use crate::resolution::{self, ResolvedMemberKind, ResolvedType};
use al_syntax::type_resolver::{TypeResolver, VariableScope};
use al_workspace::{Workspace, WorkspaceStateError};
use tree_sitter::{Node, Tree};

/// Where a bare name finds its declaration, nearest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Reach {
    With,
    Local,
    ImplicitRecord,
    Object,
    OwnField,
}

/// The nearest declaration of a name at one use.
struct Binding {
    reach: Reach,
    what: String,
}

/// One parsed file of the workspace.
pub(super) struct File<'a> {
    workspace: &'a Workspace,
    uri: &'a Url,
    text: &'a str,
    tree: &'a Tree,
    resolver: TypeResolver<'a>,
}

/// The names of a rename, without quotes.
#[derive(Clone, Copy)]
pub(super) struct Names<'a> {
    pub(super) old: &'a str,
    pub(super) new: &'a str,
}

impl Names<'_> {
    /// A change of case only: the name still refers to the same declaration.
    fn same(&self) -> bool {
        same_name(self.old, self.new)
    }
}

fn same_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

impl<'a> File<'a> {
    pub(super) fn new(
        workspace: &'a Workspace,
        uri: &'a Url,
        text: &'a str,
        tree: &'a Tree,
    ) -> Self {
        Self {
            workspace,
            uri,
            text,
            tree,
            resolver: TypeResolver::new(tree, text),
        }
    }

    fn source(&self) -> &'a [u8] {
        self.text.as_bytes()
    }

    fn node(&self, range: &tree_sitter::Range) -> Option<Node<'a>> {
        self.tree
            .root_node()
            .descendant_for_byte_range(range.start_byte, range.end_byte)
    }

    fn position(&self, node: Node<'a>) -> Position {
        let range: Range = al_syntax::ts_range_to_syntax(&node.range(), self.source()).into();
        range.start
    }

    fn clean(&self, node: Node<'a>) -> Option<String> {
        al_syntax::node_text_clean(node, self.source())
    }

    /// Refuses the rename when the edited use at `range` would refer to a
    /// nearer declaration of the new name. `reach` is where the renamed
    /// symbol is declared, seen from its own object.
    pub(super) fn check_edited_use(
        &self,
        range: &tree_sitter::Range,
        reach: Reach,
        names: Names<'_>,
    ) -> Result<(), RenameError> {
        if names.same() {
            return Ok(());
        }
        let Some(node) = self.node(range).map(outermost_name) else {
            return Ok(());
        };
        if !is_bare_use(node, self.source()) || self.is_field_argument(node) {
            return Ok(());
        }
        // A use in another object can reach the symbol by a nearer way than
        // its declaration does, as a field through `with`.
        let reach = self
            .binding(node, names.old)?
            .map_or(reach, |binding| binding.reach.min(reach));
        match self.binding(node, names.new)? {
            Some(nearer) if nearer.reach < reach => {
                Err(self.refusal(node, names.old, names, &nearer.what))
            }
            _ => Ok(()),
        }
    }

    /// Refuses the rename when a use of the new name inside `scope`, which
    /// the rename leaves alone, would refer to the renamed symbol. `callable`
    /// says whether the symbol is a procedure, which a call can reach.
    pub(super) fn check_other_uses(
        &self,
        scope: Node<'a>,
        reach: Reach,
        callable: bool,
        names: Names<'_>,
    ) -> Result<(), RenameError> {
        if names.same() {
            return Ok(());
        }
        for node in self.other_uses(scope, callable, names.new) {
            let current = self.binding(node, names.new)?;
            if current.as_ref().is_none_or(|found| found.reach > reach) {
                let what = format!("the renamed '{}'", names.old);
                return Err(self.refusal(node, names.new, names, &what));
            }
        }
        Ok(())
    }

    /// Refuses the rename when a use of the new name in this file, which the
    /// rename leaves alone, would reach the renamed member of `table` through
    /// `with` or an implicit record.
    pub(super) fn check_record_uses(
        &self,
        table: &str,
        callable: bool,
        names: Names<'_>,
    ) -> Result<(), RenameError> {
        if names.same() || !contains_name(self.text, names.new) {
            return Ok(());
        }
        for node in self.other_uses(self.tree.root_node(), callable, names.new) {
            let Some(reach) = self.record_reach(node, table)? else {
                continue;
            };
            let current = self.binding(node, names.new)?;
            if current.as_ref().is_none_or(|found| found.reach > reach) {
                let what = format!("the renamed '{}'", names.old);
                return Err(self.refusal(node, names.new, names, &what));
            }
        }
        Ok(())
    }

    /// How the code at `node` reaches the members of `table` without naming a
    /// record. `None` when it does not.
    fn record_reach(
        &self,
        node: Node<'a>,
        table: &str,
    ) -> Result<Option<Reach>, WorkspaceStateError> {
        for value in with_records(node) {
            let receiver = self.record_type(value)?;
            if receiver
                .and_then(|receiver| receiver.type_subtype)
                .is_some_and(|name| same_name(&name, table))
            {
                return Ok(Some(Reach::With));
            }
        }
        Ok(self
            .implicit_tables(node)
            .iter()
            .any(|name| same_name(name, table))
            .then_some(Reach::ImplicitRecord))
    }

    /// The type of the expression `value` of a `with` statement.
    fn record_type(&self, value: Node<'a>) -> Result<Option<ResolvedType>, WorkspaceStateError> {
        resolution::resolve_expression_type(
            self.workspace,
            self.uri,
            self.text,
            self.tree,
            value.utf8_text(self.source()).unwrap_or_default(),
            self.position(value),
        )
    }

    /// The bare uses of `name` in the code under `scope`. A call counts only
    /// when the symbol in question is `callable`.
    fn other_uses(&self, scope: Node<'a>, callable: bool, name: &str) -> Vec<Node<'a>> {
        let mut ranges = Vec::new();
        al_syntax::walk_tree(scope, &mut |node| {
            if is_name_node(node)
                && node.parent().is_none_or(|parent| !is_name_node(parent))
                && al_syntax::node_text_clean(node, self.source())
                    .is_some_and(|text| same_name(&text, name))
            {
                ranges.push(node.range());
            }
        });
        ranges
            .iter()
            .filter_map(|range| self.node(range))
            .map(outermost_name)
            .filter(|node| {
                in_code(*node)
                    && is_bare_use(*node, self.source())
                    && !self.is_field_argument(*node)
                    && (callable || !is_call(*node))
            })
            .collect()
    }

    fn refusal(&self, node: Node<'a>, used: &str, names: Names<'_>, what: &str) -> RenameError {
        RenameError::ChangedMeaning {
            old_name: names.old.to_string(),
            new_name: names.new.to_string(),
            used: used.to_string(),
            what: what.to_string(),
            path: self
                .uri
                .to_file_path()
                .ok()
                .and_then(|path| path.file_name().map(|name| name.to_string_lossy().into()))
                .unwrap_or_else(|| self.uri.to_string()),
            line: self.position(node).line + 1,
        }
    }

    /// The nearest declaration of `name` for the use at `node`. `None` when
    /// the name is a system function, an object or unknown.
    fn binding(&self, node: Node<'a>, name: &str) -> Result<Option<Binding>, WorkspaceStateError> {
        let position = self.position(node);
        let call = is_call(node);

        for value in with_records(node) {
            let record = value.utf8_text(self.source()).unwrap_or_default();
            let receiver = self.record_type(value)?;
            let found = match &receiver {
                Some(receiver) => self.has_member(receiver, name)?,
                // The record is unknown, so its members are too.
                None => true,
            };
            if found {
                return Ok(Some(Binding {
                    reach: Reach::With,
                    what: format!("a member of '{record}'"),
                }));
            }
        }

        let variables = self.resolver.variables_at(position.into());
        if !call {
            if let Some(local) = variables.iter().find(|decl| {
                same_name(&decl.name, name)
                    && matches!(
                        decl.scope,
                        VariableScope::Local
                            | VariableScope::Parameter
                            | VariableScope::ReturnValue
                    )
            }) {
                return Ok(Some(Binding {
                    reach: Reach::Local,
                    what: format!("the {} '{}'", local.scope, local.name),
                }));
            }
        }

        for table in self.implicit_tables(node) {
            let record = ResolvedType {
                type_name: "Record".to_string(),
                type_subtype: Some(table.clone()),
            };
            if self.has_member(&record, name)? {
                return Ok(Some(Binding {
                    reach: Reach::ImplicitRecord,
                    what: format!("a member of table '{table}'"),
                }));
            }
        }

        let Some(object) = ancestors(node).find(|n| n.kind() == "object_declaration") else {
            return Ok(None);
        };
        if !call {
            if let Some(global) = variables
                .iter()
                .find(|decl| decl.scope == VariableScope::Global && same_name(&decl.name, name))
            {
                return Ok(Some(Binding {
                    reach: Reach::Object,
                    what: format!("the global variable '{}'", global.name),
                }));
            }
        }
        if let Some(procedure) = self.procedure_named(object, name) {
            return Ok(Some(Binding {
                reach: Reach::Object,
                what: format!("the procedure '{procedure}'"),
            }));
        }
        if !call && is_table(object) {
            if let Some(table) = variables
                .iter()
                .find(|decl| decl.scope == VariableScope::TriggerImplicit && decl.name == "Rec")
                .and_then(|decl| decl.type_subtype.clone())
            {
                let record = ResolvedType {
                    type_name: "Record".to_string(),
                    type_subtype: Some(table.clone()),
                };
                if resolution::find_field_under(self.text, object, name).is_some()
                    || self.has_member(&record, name)?
                {
                    return Ok(Some(Binding {
                        reach: Reach::OwnField,
                        what: format!("a field of table '{table}'"),
                    }));
                }
            }
        }
        Ok(None)
    }

    /// Whether code with an implicit `receiver` reaches `name` in it. The
    /// global variables of a table are not reachable from outside it.
    fn has_member(&self, receiver: &ResolvedType, name: &str) -> Result<bool, WorkspaceStateError> {
        let member = resolution::resolve_member(self.workspace, self.uri, receiver, name)?;
        Ok(
            member
                .is_some_and(|member| !matches!(member.kind, ResolvedMemberKind::Variable { .. })),
        )
    }

    fn procedure_named(&self, object: Node<'a>, name: &str) -> Option<String> {
        let body = object.child_by_field_name("body")?;
        let mut cursor = body.walk();
        let found = body
            .children(&mut cursor)
            .filter(|child| child.kind() == "procedure_declaration")
            .filter_map(|child| self.clean(child.child_by_field_name("name")?))
            .find(|declared| same_name(declared, name));
        found
    }

    /// The tables whose fields the code at `node` reaches without a record
    /// variable, nearest first. Empty in a table, whose own fields come after
    /// its globals.
    fn implicit_tables(&self, node: Node<'a>) -> Vec<String> {
        let mut tables = Vec::new();
        let mut trigger = None;
        for ancestor in ancestors(node) {
            match ancestor.kind() {
                "trigger_declaration" => {
                    trigger = ancestor
                        .child_by_field_name("name")
                        .and_then(|name| self.clean(name));
                }
                "object_section" => tables.extend(self.dataitem_table(ancestor)),
                "object_declaration" => {
                    let kind = ancestor.child_by_field_name("kind").map(|kind| kind.kind());
                    match kind {
                        Some("kw_table" | "kw_tableextension") => return Vec::new(),
                        Some("kw_codeunit") => {
                            if trigger.as_deref().is_some_and(|t| same_name(t, "OnRun")) {
                                tables.extend(object_property(ancestor, self.source(), "TableNo"));
                            }
                        }
                        Some("kw_pageextension") => tables.extend(self.extended_table(ancestor)),
                        _ => {
                            tables.extend(object_property(ancestor, self.source(), "SourceTable"));
                        }
                    }
                }
                _ => {}
            }
        }
        tables
    }

    /// The table of a `dataitem(Name; Table)` section.
    fn dataitem_table(&self, section: Node<'a>) -> Option<String> {
        let keyword = section.child(0)?.utf8_text(self.source()).ok()?;
        if !same_name(keyword, "dataitem") {
            return None;
        }
        let mut cursor = section.walk();
        let header = section
            .children(&mut cursor)
            .find(|child| child.kind() == "parenthesized_block")?;
        let mut header_cursor = header.walk();
        let table = header
            .named_children(&mut header_cursor)
            .skip_while(|child| child.kind() != "semicolon")
            .filter(|child| child.kind() != "semicolon")
            .last()?;
        self.clean(table)
    }

    /// The source table of the page that a page extension extends.
    fn extended_table(&self, extension: Node<'a>) -> Option<String> {
        let page = al_syntax::object_extends_target(extension, self.source())?;
        let page = page.rsplit('.').next().unwrap_or(&page);
        if let Some(path) = self.workspace.file_index.object_path(page) {
            let entry = self.workspace.file_index.cached_parse_entry(&path)?;
            let source = entry.0.as_bytes();
            let root = entry.1.root_node();
            let mut cursor = root.walk();
            let table = root
                .children(&mut cursor)
                .filter(|object| object.kind() == "object_declaration")
                .filter(|object| {
                    object
                        .child_by_field_name("name")
                        .and_then(|name| al_syntax::node_text_clean(name, source))
                        .is_some_and(|name| same_name(&name, page))
                })
                .find_map(|object| object_property(object, source, "SourceTable"));
            return table;
        }
        self.workspace
            .symbols
            .get_by_name(page)
            .into_iter()
            .filter(|entry| entry.kind == al_symbols::ObjectKind::Page)
            .find_map(|entry| {
                entry
                    .properties
                    .iter()
                    .find(|property| same_name(&property.name, "SourceTable"))
                    .map(|property| al_syntax::clean_identifier(&property.value))
            })
    }

    /// Whether the name at `node` is an argument that names a field of the
    /// called record, as `Amount` in `Entry.SetRange(Amount, 0)`. AL looks it
    /// up in the record, past any variable of that name.
    fn is_field_argument(&self, node: Node<'a>) -> bool {
        self.field_argument(node).unwrap_or(false)
    }

    fn field_argument(&self, node: Node<'a>) -> Option<bool> {
        // name -> primary -> postfix -> unary -> expression -> expression_list
        let mut argument = node;
        while argument.kind() != "expression" {
            argument = argument.parent()?;
            if argument.byte_range() != node.byte_range() {
                return Some(false);
            }
        }
        let list = argument.parent()?;
        let call = list.parent()?.parent()?;
        if list.kind() != "expression_list" {
            return Some(false);
        }
        let first = list.child(0)? == argument;
        let postfix = call.parent()?;
        let method = match call.kind() {
            "member_call_suffix" => call.child_by_field_name("member")?,
            "call_suffix" => call.prev_named_sibling()?,
            _ => return Some(false),
        };
        let method_name = self.clean(method)?;
        let takes_field = FIELD_ARGUMENTS
            .iter()
            .any(|(name, every)| same_name(name, &method_name) && (first || *every));
        if !takes_field {
            return Some(false);
        }
        if call.kind() == "call_suffix" {
            // `SetRange(Amount)` on the implicit record.
            let implicit = self
                .resolver
                .resolve_type("Rec", self.position(node).into());
            return Some(implicit.is_some() || !self.implicit_tables(node).is_empty());
        }
        let receiver = self
            .text
            .get(postfix.start_byte()..call.start_byte())
            .unwrap_or_default();
        let receiver = resolution::resolve_expression_type(
            self.workspace,
            self.uri,
            self.text,
            self.tree,
            receiver,
            self.position(node),
        )
        .ok()
        .flatten();
        Some(receiver.is_some_and(|receiver| same_name(&receiver.type_name, "Record")))
    }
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

/// What the rename changes: where the symbol is declared, whether a call can
/// reach it, and the node in which a bare name finds it.
struct Declared<'a> {
    reach: Reach,
    callable: bool,
    scope: Node<'a>,
    /// The table whose record carries the symbol, for a table field or a
    /// procedure of a table.
    table: Option<String>,
}

/// The variable, procedure or table field whose name starts at `decl` in
/// `file`. `None` for another symbol, which a bare name in code does not find.
fn declared<'a>(file: &File<'a>, decl: &BindKey) -> Option<Declared<'a>> {
    let position = Position {
        line: decl.1,
        character: decl.2,
    };
    let node = al_syntax::find_node_at_position(file.tree, file.text, position.into())?;
    let mut field = false;
    let mut kind = None;
    for ancestor in ancestors(node) {
        match ancestor.kind() {
            "procedure_declaration" if kind.is_none() => kind = Some((Reach::Object, true)),
            "object_variable_declaration" | "variable_declaration" if kind.is_none() => {
                kind = Some((Reach::Object, false));
            }
            // A parameter, local or return value is renamed in its procedure.
            "parameter" | "var_section" => return None,
            "object_section" => field = true,
            "object_declaration" => {
                if field && is_table(ancestor) && kind.is_none() {
                    resolution::find_field_under(
                        file.text,
                        ancestor,
                        &file.clean(outermost_name(node))?,
                    )?;
                    kind = Some((Reach::OwnField, false));
                }
                let (reach, callable) = kind?;
                let on_record = callable || reach == Reach::OwnField;
                return Some(Declared {
                    reach,
                    callable,
                    scope: ancestor,
                    table: (on_record && is_table(ancestor))
                        .then(|| table_name(ancestor, file.source()))
                        .flatten(),
                });
            }
            _ => {}
        }
    }
    None
}

/// What the edited and the other files have to be checked against.
pub(super) struct Reachable {
    reach: Option<Reach>,
    /// The tables whose record carries the renamed symbol, and whether it is
    /// a procedure.
    tables: Vec<(String, bool)>,
}

/// Checks the object of each declaration in `targets`, and returns what the
/// uses have to be checked against.
pub(super) fn check_declarations(
    workspace: &Workspace,
    targets: &[BindKey],
    names: Names<'_>,
) -> Result<Reachable, RenameError> {
    let mut reachable = Reachable {
        reach: None,
        tables: Vec::new(),
    };
    for target in targets {
        let Ok(uri) = Url::parse(&target.0) else {
            continue;
        };
        let Some((text, tree)) = parsed(workspace, &uri) else {
            continue;
        };
        let file = File::new(workspace, &uri, &text, &tree);
        let Some(declared) = declared(&file, target) else {
            continue;
        };
        declared.check(&file, names)?;
        reachable.reach = Some(declared.reach);
        if let Some(table) = declared.table {
            reachable.tables.push((table, declared.callable));
        }
    }
    Ok(reachable)
}

/// The open document, or else the indexed file.
fn parsed(workspace: &Workspace, uri: &Url) -> Option<(std::sync::Arc<String>, Tree)> {
    al_source::parsing::get_or_parse(&workspace.documents, uri).or_else(|| {
        workspace
            .file_index
            .get_cached_parse(&uri.to_file_path().ok()?)
            .map(|(text, tree)| (text.into(), tree))
    })
}

impl Reachable {
    pub(super) fn check_edited_use(
        &self,
        file: &File<'_>,
        range: &tree_sitter::Range,
        names: Names<'_>,
    ) -> Result<(), RenameError> {
        match self.reach {
            Some(reach) => file.check_edited_use(range, reach, names),
            None => Ok(()),
        }
    }

    pub(super) fn check_record_uses(
        &self,
        file: &File<'_>,
        names: Names<'_>,
    ) -> Result<(), RenameError> {
        for (table, callable) in &self.tables {
            file.check_record_uses(table, *callable, names)?;
        }
        Ok(())
    }
}

impl<'a> Declared<'a> {
    /// Refuses the rename when the object that declares the symbol also
    /// declares the new name, or has uses of it that would change.
    fn check(&self, file: &File<'a>, names: Names<'_>) -> Result<(), RenameError> {
        if names.same() {
            return Ok(());
        }
        let existing = match self.reach {
            Reach::OwnField => resolution::find_field_under(file.text, self.scope, names.new)
                .map(|_| (names.new.to_string(), "field")),
            _ => self.existing_member(file, names.new),
        };
        if let Some((existing, what)) = existing {
            return Err(RenameError::Collision {
                old_name: names.old.to_string(),
                new_name: existing,
                what,
                scope: self
                    .scope
                    .child_by_field_name("name")
                    .and_then(|name| file.clean(name))
                    .unwrap_or_default(),
            });
        }
        file.check_other_uses(self.scope, self.reach, self.callable, names)
    }

    /// A global variable or procedure named `name`. Two procedures can share
    /// a name, so a procedure only collides with a variable here.
    fn existing_member(&self, file: &File<'a>, name: &str) -> Option<(String, &'static str)> {
        let inside = self.scope.child_by_field_name("name").unwrap_or(self.scope);
        file.resolver
            .variables_at(file.position(inside).into())
            .into_iter()
            .find(|decl| decl.scope == VariableScope::Global && same_name(&decl.name, name))
            .map(|decl| (decl.name, "global variable"))
            .or_else(|| {
                (!self.callable)
                    .then(|| file.procedure_named(self.scope, name))
                    .flatten()
                    .map(|name| (name, "procedure"))
            })
    }
}

fn ancestors<'a>(node: Node<'a>) -> impl Iterator<Item = Node<'a>> {
    std::iter::successors(node.parent(), |n| n.parent())
}

/// The record expression of each `with` statement whose body holds `node`,
/// innermost first.
fn with_records<'a>(node: Node<'a>) -> impl Iterator<Item = Node<'a>> {
    ancestors(node)
        .filter(|n| n.kind() == "with_statement")
        .filter_map(|with| with.child_by_field_name("value"))
        .filter(move |value| value.end_byte() < node.end_byte())
}

/// Whether `text` holds `name` in any letter case, to skip most files.
fn contains_name(text: &str, name: &str) -> bool {
    text.len() >= name.len()
        && text
            .as_bytes()
            .windows(name.len())
            .any(|window| window.eq_ignore_ascii_case(name.as_bytes()))
}

fn is_table(object: Node) -> bool {
    object
        .child_by_field_name("kind")
        .is_some_and(|kind| matches!(kind.kind(), "kw_table" | "kw_tableextension"))
}

/// The name of the table that `object` declares or extends.
fn table_name(object: Node, source: &[u8]) -> Option<String> {
    al_syntax::object_extends_target(object, source)
        .or_else(|| al_syntax::node_text_clean(object.child_by_field_name("name")?, source))
}

/// A node that spells a name. `Report` and `Text` are keywords that can also
/// name a variable.
fn is_name_node(node: Node) -> bool {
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

/// The widest name node with the span of `node`.
fn outermost_name(mut node: Node) -> Node {
    while let Some(parent) = node.parent() {
        if !is_name_node(parent) || parent.byte_range() != node.byte_range() {
            break;
        }
        node = parent;
    }
    node
}

/// Whether `node` is in the statements of a procedure or trigger.
fn in_code(node: Node) -> bool {
    ancestors(node).any(|n| n.kind() == "begin_end_block")
}

/// Whether `node` is a use that AL looks up from the code around it, and
/// not a declaration, a type or a member after `.` or `::`.
fn is_bare_use(node: Node, source: &[u8]) -> bool {
    if is_member_access(node) {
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
            let after_access = node
                .prev_sibling()
                .and_then(|before| before.utf8_text(source).ok())
                .is_some_and(|before| matches!(before, "." | "::"));
            !after_access && parent.child_by_field_name("name") != Some(node)
        }
        _ => false,
    }
}

/// Whether `node` is followed by an argument list.
fn is_call(node: Node) -> bool {
    let callee = match node.parent() {
        Some(parent) if parent.kind() == "primary_expression" => parent,
        _ => node,
    };
    callee
        .next_sibling()
        .is_some_and(|next| matches!(next.kind(), "call_suffix" | "parenthesized_block"))
}

/// The object name in a property of `object`, as `Customer` in
/// `SourceTable = Customer;`.
fn object_property(object: Node, source: &[u8], property: &str) -> Option<String> {
    let body = object.child_by_field_name("body")?;
    let mut cursor = body.walk();
    let value = body
        .children(&mut cursor)
        .filter(|child| child.kind() == "property_assignment")
        .find(|child| {
            child
                .child_by_field_name("name")
                .and_then(|name| name.utf8_text(source).ok())
                .is_some_and(|name| same_name(name, property))
        })?
        .child_by_field_name("value")?
        .utf8_text(source)
        .ok()?;
    let table = al_syntax::clean_identifier(value.trim());
    (!table.is_empty()).then_some(table)
}

#[cfg(test)]
mod tests;
