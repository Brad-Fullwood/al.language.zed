//! Refuses a rename that would change what a name refers to.
//!
//! `al_syntax::binding` states which declaration a bare name in AL code refers
//! to.
//!
//! A rename changes a meaning in two ways. A use that the rename edits can
//! meet a nearer declaration of the new name, and a use that the rename leaves
//! alone can meet the renamed declaration. The code compiles in both cases
//! when the types agree, so the rename is refused and names the use.

use al_syntax::binding::{
    ancestors, field_argument, in_code, is_bare_use, is_call, is_name_node, is_table,
    outermost_name, table_name, with_records, Reach,
};
use al_syntax::IdentifierText;
use url::Url;

use super::{BindKey, RenameError};
use crate::queries::{Position, Range};
use crate::resolution::{self, ResolvedMemberKind, ResolvedType};
use al_syntax::type_resolver::{TypeResolver, VariableScope};
use al_workspace::{Workspace, WorkspaceStateError};
use tree_sitter::{Node, Tree};

// Reach groups all explicit `with` records together. Break ties by their
// lookup order at this use: with_records yields the innermost record first.
type LookupOrder = (Reach, usize);

/// The nearest declaration of a name at one use.
struct Binding {
    reach: LookupOrder,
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
    a.is_identifier(b)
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
        let reach = (reach, 0);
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
            if current
                .as_ref()
                .is_none_or(|found| found.reach > (reach, 0))
            {
                let what = format!("the renamed '{}'", names.old);
                return Err(self.refusal(node, names.new, names, &what));
            }
        }
        Ok(())
    }

    /// Refuses the rename when a use of the new name in this file, which the
    /// rename leaves alone, would reach the renamed member of `table` through
    /// `with` or an implicit record.
    fn check_record_uses(&self, table: &RecordMember, names: Names<'_>) -> Result<(), RenameError> {
        if names.same() || !al_syntax::contains_identifier(self.text, names.new) {
            return Ok(());
        }
        for node in self.other_uses(self.tree.root_node(), table.callable, names.new) {
            let Some(reach) = self.record_reach(node, table, names.old)? else {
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
        table: &RecordMember,
        old: &str,
    ) -> Result<Option<LookupOrder>, WorkspaceStateError> {
        for (depth, value) in with_records(node).enumerate() {
            if let Some(receiver) = self.record_type(value)? {
                if self.carries(&receiver, table, old)? {
                    return Ok(Some((Reach::With, depth)));
                }
            }
        }
        for name in self.implicit_tables(node) {
            let receiver = ResolvedType {
                type_name: "Record".to_string(),
                type_subtype: Some(name),
            };
            if self.carries(&receiver, table, old)? {
                return Ok(Some((Reach::ImplicitRecord, 0)));
            }
        }
        Ok(None)
    }

    fn carries(
        &self,
        receiver: &ResolvedType,
        table: &RecordMember,
        old: &str,
    ) -> Result<bool, WorkspaceStateError> {
        let Some(name) = receiver.type_subtype.as_deref() else {
            return Ok(false);
        };
        // A qualified subtype can name a different table with the same short
        // name. Let member resolution handle namespaces and quoted dots.
        if same_name(name, &table.name) {
            return Ok(true);
        }
        if !name.contains('.') && !table.name.contains('.') {
            return Ok(false);
        }
        let Some(member) = resolution::resolve_member(self.workspace, self.uri, receiver, old)?
        else {
            return Ok(false);
        };
        let range = match member.kind {
            ResolvedMemberKind::Field { range: Some(range) }
            | ResolvedMemberKind::Procedure {
                range: Some(range), ..
            } => range,
            _ => return Ok(false),
        };
        Ok(member
            .uri
            .as_ref()
            .is_some_and(|uri| uri.as_str() == table.key.0)
            && (range.start.line, range.start.character) == (table.key.1, table.key.2))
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

        for (depth, value) in with_records(node).enumerate() {
            let record = value.utf8_text(self.source()).unwrap_or_default();
            let receiver = self.record_type(value)?;
            let found = match &receiver {
                Some(receiver) => self.has_member(receiver, name)?,
                // The record is unknown, so its members are too.
                None => true,
            };
            if found {
                return Ok(Some(Binding {
                    reach: (Reach::With, depth),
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
                    reach: (Reach::Local, 0),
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
                    reach: (Reach::ImplicitRecord, 0),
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
                    reach: (Reach::Object, 0),
                    what: format!("the global variable '{}'", global.name),
                }));
            }
        }
        if let Some(procedure) = self.procedure_named(object, name) {
            return Ok(Some(Binding {
                reach: (Reach::Object, 0),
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
                        reach: (Reach::OwnField, 0),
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
        resolution::members::implicit_tables(self.workspace, self.uri, &self.resolver, node)
    }

    /// Whether the name at `node` is an argument that names a field of the
    /// called record, as `Amount` in `Entry.SetRange(Amount, 0)`. AL looks it
    /// up in the record, past any variable of that name.
    fn is_field_argument(&self, node: Node<'a>) -> bool {
        let Some(argument) = field_argument(node, self.source()) else {
            return false;
        };
        let position = self.position(node);
        let Some(receiver) = argument.receiver_text(self.source()) else {
            // `SetRange(Amount)` on the implicit record.
            return with_records(node).next().is_some()
                || ancestors(node).any(is_table)
                || !self.implicit_tables(node).is_empty();
        };
        resolution::resolve_expression_type(
            self.workspace,
            self.uri,
            self.text,
            self.tree,
            receiver,
            position,
        )
        .ok()
        .flatten()
        .is_some_and(|receiver| same_name(&receiver.type_name, "Record"))
    }
}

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

struct RecordMember {
    name: String,
    callable: bool,
    key: BindKey,
}

/// What the edited and the other files have to be checked against.
pub(super) struct Reachable {
    reach: Option<Reach>,
    /// The tables whose record carries the renamed symbol, and whether it is
    /// a procedure.
    tables: Vec<RecordMember>,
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
            reachable.tables.push(RecordMember {
                name: table,
                callable: declared.callable,
                key: target.clone(),
            });
        }
    }
    Ok(reachable)
}

/// The open document, or else the indexed file.
pub(super) fn parsed(workspace: &Workspace, uri: &Url) -> Option<(std::sync::Arc<String>, Tree)> {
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
        for table in &self.tables {
            file.check_record_uses(table, names)?;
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

#[cfg(test)]
mod tests;
