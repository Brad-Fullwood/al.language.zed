//! Basic type inference for AL code.
//!
//! Extracts variable declarations and their types from the current scope
//! by walking the tree-sitter AST. Handles local variables, global variables,
//! parameters, and trigger-implicit variables (Rec, xRec, etc.).
use super::types::SyntaxPosition as Position;
use crate::IdentifierText;
use std::{cell::RefCell, collections::HashMap, rc::Rc};
use tracing::{debug, trace};
use tree_sitter::{Node, Tree};

/// A resolved variable declaration with its type information.
#[derive(Debug, Clone, PartialEq)]
pub struct VariableDecl {
    pub name: String,
    /// The declared type, including generic arguments for lists and dictionaries.
    /// Use [`Self::type_keyword`] for dispatch by receiver kind.
    pub type_name: String,
    /// A single decoded object name, or the original AL spelling of a
    /// qualified name (including quotes around individual segments).
    pub type_subtype: Option<String>,
    /// A dot inside a quoted object name is not a namespace separator.
    pub subtype_is_qualified: bool,
    pub is_var: bool,
    pub scope: VariableScope,
    /// Source anchor for the declaration. For explicit declarations this is
    /// the variable name itself, so definition/binding queries use the same
    /// canonical location whether the cursor is on the declaration or a use.
    pub range: tree_sitter::Range,
}

impl VariableDecl {
    /// The receiver kind without the arguments used for method signatures.
    /// Match the same collection syntax as editor member resolution, so a
    /// name such as `ListPage` cannot acquire the methods of a list.
    #[must_use]
    pub fn type_keyword(&self) -> &str {
        option_keyword(&self.type_name).unwrap_or_else(|| {
            collection_arguments(&self.type_name).map_or(&self.type_name, |(name, _, _)| name)
        })
    }
}

/// An inline Option carries its own list, including any unnamed ordinals.
/// A name such as OptionPage is a different type.
pub fn option_keyword(text: &str) -> Option<&str> {
    let (word, rest) = text.split_at_checked("Option".len())?;
    (word.eq_ignore_ascii_case("Option")
        && (rest.is_empty() || rest.starts_with(char::is_whitespace) || rest.starts_with('/')))
    .then_some(word)
}

/// The element type, or the key and value types. A dictionary value can
/// itself be a collection containing commas and length-qualified types.
pub fn collection_arguments(text: &str) -> Option<(&str, &str, Option<&str>)> {
    let (head, tail) = text.split_once('[')?;
    let mut words = head.split_whitespace();
    let name = words.next()?;
    if !words.next()?.eq_ignore_ascii_case("of") || words.next().is_some() {
        return None;
    }
    let args = tail.strip_suffix(']')?.trim();
    if name.eq_ignore_ascii_case("List") {
        return Some((name, args, None));
    }
    if !name.eq_ignore_ascii_case("Dictionary") {
        return None;
    }
    let mut depth = 0usize;
    let mut quoted = false;
    for (index, ch) in args.char_indices() {
        match ch {
            '"' => quoted = !quoted,
            _ if quoted => {}
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                return Some((name, args[..index].trim(), Some(args[index + 1..].trim())))
            }
            _ => {}
        }
    }
    None
}

/// The scope in which a variable was declared.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VariableScope {
    /// Local variable in a procedure/trigger var section.
    Local,
    Parameter,
    /// Named return value, as `Total` in `procedure Sum() Total: Decimal`.
    ReturnValue,
    /// Global variable in the object's var section.
    Global,
    SelfImplicit,
    /// Implicit trigger variable (Rec, xRec, CurrPage, etc.).
    TriggerImplicit,
}

impl std::fmt::Display for VariableScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            VariableScope::Local => "local variable",
            VariableScope::Parameter => "parameter",
            VariableScope::ReturnValue => "return value",
            VariableScope::Global => "global variable",
            VariableScope::SelfImplicit => "self",
            VariableScope::TriggerImplicit => "trigger variable",
        })
    }
}

/// Maps a tree-sitter object kind (e.g. "table", "page") to the corresponding
/// AL type name used for builtin method lookup (e.g. "Record", "Page").
///
/// For table/tableextension the AL runtime type is `Record` (not `Table`).
/// For all other object types the display_name from language_data is used,
/// falling back to the raw kind string for types not yet in the data file.
pub fn object_kind_to_al_type(kind: &str) -> String {
    // Semantic overrides: these cannot be derived from display_name alone
    // because the AL runtime type differs from the object keyword.
    match kind.to_ascii_lowercase().as_str() {
        "table" | "tableextension" => return "Record".to_string(),
        "page" | "pageextension" => return "Page".to_string(),
        "report" | "reportextension" => return "Report".to_string(),
        _ => {}
    }

    if let Some(ot) = super::language_data::object_type_by_keyword(kind) {
        return ot.display_name.clone();
    }

    // Unknown type — fall back to the raw kind; callers tolerate this.
    kind.to_string()
}

/// Cache key for a resolution scope: (enclosing procedure node id, enclosing
/// object node id).
type ScopeKey = (Option<usize>, Option<usize>);

/// AL resolves locals before the variables shared by all members of an
/// object. Keeping the two lists separate avoids copying the globals into
/// every procedure while a document is highlighted.
struct ScopeVariables {
    local: Vec<VariableDecl>,
    shared: Rc<Vec<VariableDecl>>,
}

impl ScopeVariables {
    fn iter(&self) -> impl Iterator<Item = &VariableDecl> {
        self.local.iter().chain(self.shared.iter())
    }
}

pub struct TypeResolver<'a> {
    tree: &'a Tree,
    source: &'a [u8],
    /// Byte offset of the start of each line, built lazily so repeated
    /// position→node lookups don't re-scan the file per call.
    line_index: std::cell::OnceCell<crate::SourceLines<'a>>,
    scope_cache: RefCell<HashMap<ScopeKey, Rc<ScopeVariables>>>,
    // Both maps belong to one immutable tree. A node ID identifies an
    // object within that tree, and None is the file-level fallback.
    object_cache: RefCell<HashMap<Option<usize>, Rc<Vec<VariableDecl>>>>,
}

impl<'a> TypeResolver<'a> {
    pub fn new(tree: &'a Tree, text: &'a str) -> Self {
        Self {
            tree,
            source: text.as_bytes(),
            line_index: std::cell::OnceCell::new(),
            scope_cache: RefCell::default(),
            object_cache: RefCell::default(),
        }
    }

    /// Resolve the type of a named identifier at a given position.
    ///
    /// Searches in order: local variables, parameters, return value, global variables,
    /// trigger-implicit variables.
    pub fn resolve_type(&self, name: &str, position: Position) -> Option<VariableDecl> {
        let vars = self.scoped_variables(position);
        let result = vars.iter().find(|v| v.name.is_identifier(name)).cloned();
        match &result {
            Some(decl) => debug!(
                name,
                line = position.line,
                character = position.character,
                type_name = %decl.type_name,
                type_subtype = ?decl.type_subtype,
                scope = ?decl.scope,
                "resolve_type: found"
            ),
            None => debug!(
                name,
                line = position.line,
                character = position.character,
                "resolve_type: not found"
            ),
        }
        result
    }

    /// Whether a declaration carries the `temporary` keyword.
    ///
    /// Walks up from the declaration's name to the enclosing declaration and
    /// looks for the `kw_temporary` token. Matching the token, not the text,
    /// keeps a quoted name such as `"Temporary Sales"` from counting.
    pub fn is_temporary(&self, decl: &VariableDecl) -> bool {
        let point = decl.range.start_point;
        let Some(mut node) = self
            .tree
            .root_node()
            .descendant_for_point_range(point, point)
        else {
            return false;
        };
        loop {
            if matches!(
                node.kind(),
                "regular_variable_declaration"
                    | "variable_declaration"
                    | "object_variable_declaration"
                    | "parameter"
            ) && has_temporary_keyword(node)
            {
                return true;
            }
            if matches!(
                node.kind(),
                "var_section"
                    | "object_var_section"
                    | "procedure_declaration"
                    | "trigger_declaration"
            ) {
                return false;
            }
            let Some(parent) = node.parent() else {
                return false;
            };
            node = parent;
        }
    }

    /// Get all variable declarations visible at a given position.
    ///
    /// Includes: local vars in current procedure, parameters,
    /// global vars, and trigger-implicit variables.
    pub fn variables_at(&self, position: Position) -> Vec<VariableDecl> {
        self.scoped_variables(position).iter().cloned().collect()
    }

    /// Node at an editor position, using this resolver's UTF-16 line index.
    pub fn node_at(&self, position: Position) -> Option<Node<'a>> {
        let line = self.line_index().line(position.line as usize);
        let point = crate::navigation::point_on_line(line, position);
        self.tree
            .root_node()
            .descendant_for_point_range(point, point)
    }

    /// Whether this object's directives override the app's implicit record scope.
    pub fn implicit_with_override(
        &self,
        node: Node<'_>,
        symbols: impl FnOnce() -> std::sync::Arc<[String]>,
    ) -> Option<bool> {
        let object = std::iter::once(node)
            .chain(crate::binding::ancestors(node))
            .find(|n| n.kind() == "object_declaration")?;
        crate::preprocessor::implicit_with_override(
            self.tree,
            self.source,
            object.start_byte(),
            symbols,
        )
    }

    /// Record contexts visible here, before applying app and object settings.
    pub fn implicit_records(&self, node: Node<'_>) -> Vec<crate::binding::RecordScope> {
        crate::binding::implicit_records(node, self.source)
    }

    /// Memoized scope resolution backing [`variables_at`]/[`resolve_type`].
    ///
    /// The visible-variable set only depends on the enclosing procedure and
    /// object of `position`, so results are cached per (procedure, object)
    /// node-id pair for the lifetime of this resolver.
    fn scoped_variables(&self, position: Position) -> Rc<ScopeVariables> {
        let line = self.line_index().line(position.line as usize);
        let point = crate::navigation::point_on_line(line, position);
        // Follow the cursor down once. Looking up an object by row alone
        // confuses adjacent objects after joining lines in the editor.
        let mut cursor = self.tree.walk();
        let path = std::iter::from_fn(|| {
            cursor.goto_first_child_for_point(point)?;
            let node = cursor.node();
            // Tree-sitter can also return the next child in whitespace.
            (node.start_position() <= point).then_some(node)
        });
        self.variables_on_path(path)
    }

    /// The token walk already has the path from the root to this member.
    pub(crate) fn is_record_receiver(&self, name: &str, ancestors: &[Node<'a>]) -> bool {
        self.variables_on_path(ancestors.iter().copied())
            .iter()
            .find(|variable| variable.name.is_identifier(name))
            .is_some_and(|variable| variable.type_name.eq_ignore_ascii_case("Record"))
    }

    fn variables_on_path(&self, path: impl Iterator<Item = Node<'a>>) -> Rc<ScopeVariables> {
        let mut object = None;
        let mut proc_node = None;
        for node in path {
            match node.kind() {
                "object_declaration" => object = Some(node),
                "procedure_declaration" | "trigger_declaration" | "event_procedure_declaration" => {
                    proc_node = Some(node);
                    break;
                }
                _ => {}
            }
        }
        let key = (proc_node.map(|n| n.id()), object.map(|n| n.id()));
        if let Some(cached) = self.scope_cache.borrow().get(&key) {
            return Rc::clone(cached);
        }
        let vars = Rc::new(self.collect_scope_variables(proc_node, object));
        self.scope_cache.borrow_mut().insert(key, Rc::clone(&vars));
        vars
    }

    fn collect_scope_variables(
        &self,
        proc_node: Option<Node<'a>>,
        object: Option<Node<'a>>,
    ) -> ScopeVariables {
        let mut result = Vec::new();

        // Like the globals/source-table lookups below, `this` is scoped to the
        // object enclosing `position` so it cannot leak across objects in a
        // multi-object file.
        self.add_self_implicit_var(object, &mut result);

        if let Some(proc) = proc_node {
            self.collect_local_vars(proc, &mut result);
            self.collect_parameters(proc, &mut result);
            result.extend(self.parse_return_value(proc));

            if let Some(owner) = object {
                let trigger = proc.kind() == "trigger_declaration";
                self.add_implicit_vars(owner, trigger, &mut result);
                // A TableNo codeunit gets Rec only in OnRun. It has no xRec,
                // and its other procedures don't inherit the trigger's record.
                if trigger
                    && owner
                        .child_by_field_name("kind")
                        .is_some_and(|k| k.kind() == "kw_codeunit")
                {
                    if let Some(crate::binding::RecordScope::Table(table)) =
                        self.implicit_records(proc).first()
                    {
                        result.push(Self::record_variable("Rec", table, proc));
                    }
                }
            }
        }

        let mut objects = self.object_cache.borrow_mut();
        let shared = objects
            .entry(object.map(|obj| obj.id()))
            .or_insert_with(|| Rc::new(self.collect_object_variables(object)));
        let result = ScopeVariables {
            local: result,
            shared: Rc::clone(shared),
        };

        debug!(
            owner = ?proc_node.or(object).map(|owner| owner.start_position()),
            total = result.local.len() + result.shared.len(),
            locals = result
                .iter()
                .filter(|v| v.scope == VariableScope::Local)
                .count(),
            params = result
                .iter()
                .filter(|v| v.scope == VariableScope::Parameter)
                .count(),
            globals = result
                .iter()
                .filter(|v| v.scope == VariableScope::Global)
                .count(),
            implicit = result
                .iter()
                .filter(|v| matches!(
                    v.scope,
                    VariableScope::TriggerImplicit | VariableScope::SelfImplicit
                ))
                .count(),
            "variables_at: collected"
        );
        result
    }

    fn collect_object_variables(&self, object: Option<Node<'a>>) -> Vec<VariableDecl> {
        let mut result = Vec::new();
        let root = self.tree.root_node();
        // Rec/xRec are available across table-bound object members, including
        // page/report layout expressions outside procedure bodies. In a
        // multi-object file, the source table (like the globals below) is
        // scoped to the object enclosing `position` so a codeunit sharing the
        // file with a table does not inherit that table's Rec.
        let source_table = match object {
            Some(obj) => self.source_table_of(obj),
            None => self.find_source_table(root),
        };
        if let Some(ref table) = source_table {
            for name in ["Rec", "xRec"] {
                result.push(Self::record_variable(name, table, root));
            }
        }

        match object {
            Some(obj) => self.collect_object_global_vars(obj, &mut result),
            None => self.collect_global_vars(root, &mut result),
        }

        self.collect_dataitem_vars(object, &mut result);

        result
    }

    /// Reuse the resolver's line starts for editor positions in the same snapshot.
    pub fn line_index(&self) -> &crate::SourceLines<'a> {
        self.line_index
            .get_or_init(|| crate::SourceLines::new(self.source))
    }

    fn collect_local_vars(&self, proc_node: Node<'a>, result: &mut Vec<VariableDecl>) {
        let mut cursor = proc_node.walk();
        for child in proc_node.children(&mut cursor) {
            if child.kind() == "var_section" {
                self.collect_var_section_decls(
                    child,
                    "variable_declaration",
                    VariableScope::Local,
                    result,
                );
            }
        }
    }

    fn collect_parameters(&self, proc_node: Node<'a>, result: &mut Vec<VariableDecl>) {
        let param_list = match proc_node.child_by_field_name("parameters") {
            Some(pl) => pl,
            None => return,
        };

        let mut cursor = param_list.walk();
        for child in param_list.children(&mut cursor) {
            if child.kind() == "parameter" {
                if let Some(decl) = self.parse_parameter(child) {
                    result.push(decl);
                }
            }
        }
    }

    /// The named return value of a procedure or trigger.
    fn parse_return_value(&self, proc_node: Node<'a>) -> Option<VariableDecl> {
        let name_node = proc_node.child_by_field_name("return_var")?;
        let name = self.node_text_clean(name_node)?;
        let (type_name, type_subtype, subtype_is_qualified) =
            self.parse_type_reference(proc_node.child_by_field_name("return_type")?);
        Some(VariableDecl {
            name,
            type_name,
            type_subtype,
            subtype_is_qualified,
            is_var: false,
            scope: VariableScope::ReturnValue,
            range: name_node.range(),
        })
    }

    /// Collect the globals of every object in the file. Fallback used when no
    /// enclosing object is known; scoped callers use
    /// [`collect_object_global_vars`] to avoid cross-object leakage.
    fn collect_global_vars(&self, root: Node<'a>, result: &mut Vec<VariableDecl>) {
        let mut cursor = root.walk();
        for child in root.children(&mut cursor) {
            if child.kind() == "object_declaration" {
                self.collect_object_global_vars(child, result);
            }
        }
    }

    /// Collect the object-level `var` declarations of a single
    /// `object_declaration` node.
    fn collect_object_global_vars(&self, object: Node<'a>, result: &mut Vec<VariableDecl>) {
        let Some(body) = object.child_by_field_name("body") else {
            return;
        };
        let mut body_cursor = body.walk();
        for body_child in body.children(&mut body_cursor) {
            if body_child.kind() == "object_var_section" {
                self.collect_var_section_decls(
                    body_child,
                    "object_variable_declaration",
                    VariableScope::Global,
                    result,
                );
            }
            // Also handle standalone variable_declaration nodes
            // that appear directly in the object body (parsed as
            // variable_declaration instead of inside object_var_section)
            if body_child.kind() == "variable_declaration" {
                result
                    .extend(self.parse_var_decls_from_container(body_child, VariableScope::Global));
            }
        }
    }

    /// Collect variable declarations from a var section node.
    ///
    /// `child_kind` is the grammar node kind that wraps each declaration:
    /// - `"variable_declaration"` for local `var` sections
    /// - `"object_variable_declaration"` for object-level `var` sections
    fn collect_var_section_decls(
        &self,
        section: Node<'a>,
        child_kind: &str,
        scope: VariableScope,
        result: &mut Vec<VariableDecl>,
    ) {
        let mut cursor = section.walk();
        for child in section.children(&mut cursor) {
            if child.kind() == child_kind {
                result.extend(self.parse_var_decls_from_container(child, scope));
            }
        }
    }

    /// Parse a variable declaration from a container node (variable_declaration
    /// or object_variable_declaration), which wraps a regular_variable_declaration
    /// or label_declaration.
    fn parse_var_decls_from_container(
        &self,
        container: Node<'a>,
        scope: VariableScope,
    ) -> Vec<VariableDecl> {
        let mut cursor = container.walk();
        for child in container.children(&mut cursor) {
            if child.kind() == "regular_variable_declaration" {
                return self.parse_regular_var_decls(child, scope);
            }
            if child.kind() == "label_declaration" {
                return self.parse_label_decl(child, scope).into_iter().collect();
            }
        }
        // The container itself might be a regular_variable_declaration
        if container.kind() == "regular_variable_declaration" {
            return self.parse_regular_var_decls(container, scope);
        }
        if container.kind() == "label_declaration" {
            return self
                .parse_label_decl(container, scope)
                .into_iter()
                .collect();
        }
        Vec::new()
    }

    fn parse_regular_var_decls(&self, node: Node<'a>, scope: VariableScope) -> Vec<VariableDecl> {
        let Some(type_node) = node.child_by_field_name("type") else {
            return Vec::new();
        };
        let (type_name, type_subtype, subtype_is_qualified) = self.parse_type_reference(type_node);

        let mut cursor = node.walk();
        node.children_by_field_name("name", &mut cursor)
            .filter_map(|name_node| {
                self.node_text_clean(name_node).map(|name| VariableDecl {
                    name,
                    type_name: type_name.clone(),
                    type_subtype: type_subtype.clone(),
                    subtype_is_qualified,
                    is_var: false,
                    scope,
                    range: name_node.range(),
                })
            })
            .collect()
    }

    /// Parse a label_declaration node into a VariableDecl.
    ///
    /// Label declarations have the form: `MyLabel: Label 'text', Locked = true;`
    /// The grammar defines: name, sep, type (keyword), value (string), label_property*.
    fn parse_label_decl(&self, node: Node<'a>, scope: VariableScope) -> Option<VariableDecl> {
        let name_node = node.child_by_field_name("name")?;
        let name = self.node_text_clean(name_node)?;

        let type_node = node.child_by_field_name("type")?;
        let type_name = type_node.utf8_text(self.source).ok()?.to_string();

        Some(VariableDecl {
            name,
            type_name,
            type_subtype: None,
            subtype_is_qualified: false,
            is_var: false,
            scope,
            range: name_node.range(),
        })
    }

    fn parse_parameter(&self, node: Node<'a>) -> Option<VariableDecl> {
        let name_node = node.child_by_field_name("name")?;
        let name = self.node_text_clean(name_node)?;

        let type_node = node.child_by_field_name("type")?;
        let (type_name, type_subtype, subtype_is_qualified) = self.parse_type_reference(type_node);

        let is_var = {
            let mut cursor = node.walk();
            let result = node.children(&mut cursor).any(|c| c.kind() == "kw_var");
            result
        };
        let range = self
            .exact_declaration_name_range(node, &name)
            .unwrap_or_else(|| name_node.range());

        Some(VariableDecl {
            name,
            type_name,
            type_subtype,
            subtype_is_qualified,
            is_var,
            scope: VariableScope::Parameter,
            // A `var` parameter node starts at the `var` keyword, while the
            // binding layer identifies declarations by the name token. Using
            // the whole parameter range therefore gave declaration and usage
            // sites different binding keys and filtered every usage out of
            // find-references. Anchor the resolved declaration at its name.
            range,
        })
    }

    /// Return the narrow identifier span for a declaration name.
    ///
    /// Some parser builds expose the `parameter` field range as the complete
    /// `var Name: Type` clause even though its text helper yields `Name`. Using
    /// that broad range makes go-to-definition land on `var` and gives the
    /// declaration and its uses different canonical binding keys. Resolve the
    /// concrete identifier descendant and prefer the earliest shortest match;
    /// that also avoids selecting a same-named subtype later in the clause.
    fn exact_declaration_name_range(
        &self,
        declaration: Node<'a>,
        name: &str,
    ) -> Option<tree_sitter::Range> {
        let mut matches = Vec::new();
        let mut stack = vec![declaration];
        while let Some(node) = stack.pop() {
            if matches!(
                node.kind(),
                "identifier" | "quoted_identifier" | "name" | "name_or_keyword"
            ) && self
                .node_text_clean(node)
                .is_some_and(|text| text.is_identifier(name))
            {
                matches.push(node.range());
            }
            let mut cursor = node.walk();
            stack.extend(node.named_children(&mut cursor));
        }
        matches.into_iter().min_by_key(|range| {
            (
                range.end_byte.saturating_sub(range.start_byte),
                range.start_byte,
            )
        })
    }

    /// Parse a type_reference into its type, optional subtype and qualification.
    ///
    /// Examples:
    /// - `Integer` -> ("Integer", None)
    /// - `Record "Customer"` -> ("Record", Some("Customer"))
    /// - `Codeunit "Sales-Post"` -> ("Codeunit", Some("Sales-Post"))
    /// - `Text[100]` -> ("Text", None)
    fn parse_type_reference(&self, node: Node<'a>) -> (String, Option<String>, bool) {
        let mut type_keyword = String::new();
        let mut subtype = None;
        let mut qualified = false;

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            let kind = child.kind();

            // The grammar wraps both the keyword and the list in one node.
            // Preserve the declaration as for a collection, with no subtype.
            if kind == "option_type" {
                if let Ok(declaration) = child.utf8_text(self.source) {
                    return (declaration.trim().to_owned(), None, false);
                }
            }
            if type_keyword.is_empty() && kind.starts_with("kw_") {
                if let Ok(text) = child.utf8_text(self.source) {
                    type_keyword = text.to_string();
                }
            } else if type_keyword.is_empty()
                && (kind == "identifier" || kind == "name" || kind == "name_or_keyword")
            {
                if let Ok(text) = child.utf8_text(self.source) {
                    type_keyword = crate::clean_identifier(text);
                }
            } else if !type_keyword.is_empty() && kind == "qualified_name" {
                if let Ok(text) = child.utf8_text(self.source) {
                    subtype = Some(text.to_owned());
                    qualified = true;
                }
            } else if !type_keyword.is_empty()
                && (kind == "name_or_keyword"
                    || kind == "name"
                    || kind == "quoted_identifier"
                    || kind == "identifier"
                    || kind == "string")
            {
                if let Ok(text) = child.utf8_text(self.source) {
                    let clean = crate::clean_identifier(text.trim_matches('\''));
                    if !clean.is_empty() {
                        subtype = Some(clean);
                    }
                }
            }
        }

        // Keep the full value type so an index or Get call can recover
        // the element. Its arguments are not an object subtype.
        if type_keyword.eq_ignore_ascii_case("list")
            || type_keyword.eq_ignore_ascii_case("dictionary")
            || type_keyword.eq_ignore_ascii_case("array")
        {
            if let Ok(declaration) = node.utf8_text(self.source) {
                return (declaration.trim().to_owned(), None, false);
            }
        }

        trace!(
            type_name = %type_keyword,
            type_subtype = ?subtype,
            "parse_type_reference"
        );
        (type_keyword, subtype, qualified)
    }

    /// Inject the `this` implicit variable for the enclosing object.
    ///
    /// Scoped to `object` so `this` from one object cannot leak into a
    /// sibling object in a multi-object file; only when no enclosing object
    /// is known does it fall back to the file's first object declaration.
    fn add_self_implicit_var(&self, object: Option<Node<'a>>, result: &mut Vec<VariableDecl>) {
        if let Some(obj) = object {
            let Some(kind_node) = obj.child_by_field_name("kind") else {
                return;
            };
            let mut kind = kind_node.kind().to_string();
            if kind == "object_keyword" {
                if let Ok(text) = kind_node.utf8_text(self.source) {
                    kind = text.to_lowercase();
                }
            } else {
                kind = kind.strip_prefix("kw_").unwrap_or(&kind).to_string();
            }
            let Some(name) = super::extract_object_name(obj, self.source) else {
                return;
            };
            result.push(VariableDecl {
                name: "this".to_string(),
                type_name: object_kind_to_al_type(&kind),
                type_subtype: Some(name),
                subtype_is_qualified: false,
                is_var: false,
                scope: VariableScope::SelfImplicit,
                range: obj.range(),
            });
            return;
        }

        let Some(source) = std::str::from_utf8(self.source).ok() else {
            return;
        };
        let Some(obj) = super::navigation::find_object_declaration(self.tree, source) else {
            return;
        };

        result.push(VariableDecl {
            name: "this".to_string(),
            type_name: object_kind_to_al_type(&obj.kind),
            type_subtype: Some(obj.name),
            subtype_is_qualified: false,
            is_var: false,
            scope: VariableScope::SelfImplicit,
            range: obj.range,
        });
    }

    fn record_variable(name: &str, table: &str, scope: Node<'_>) -> VariableDecl {
        VariableDecl {
            name: name.to_string(),
            type_name: "Record".to_string(),
            type_subtype: Some(table.to_string()),
            subtype_is_qualified: false,
            is_var: false,
            scope: VariableScope::TriggerImplicit,
            range: scope.range(),
        }
    }

    /// Add trigger-implicit variables based on the object type.
    ///
    /// Rec/xRec are handled separately by the scoped source-table lookup in
    /// `collect_scope_variables` (which also applies outside trigger context
    /// for table-bound objects). The remaining implicit variables (CurrPage,
    /// CurrReport, CurrFieldNo, etc.) come from the canonical
    /// `implicit_variables.json` data file.
    fn add_implicit_vars(&self, owner: Node<'a>, in_trigger: bool, result: &mut Vec<VariableDecl>) {
        let Some(kind) = owner
            .child_by_field_name("kind")
            .and_then(|node| node.utf8_text(self.source).ok())
        else {
            return;
        };
        let kind = kind.to_ascii_lowercase();
        let base = kind.strip_suffix("extension").unwrap_or(&kind);
        let context = format!("{base}_trigger");
        for iv in super::language_data::implicit_variables() {
            if iv.name.eq_ignore_ascii_case("Rec") || iv.name.eq_ignore_ascii_case("xRec") {
                continue;
            }
            let is_current_object = matches!(iv.name.as_str(), "CurrReport" | "CurrPage");
            if (!in_trigger && !is_current_object) || !iv.context.contains(&context) {
                continue;
            }
            result.push(VariableDecl {
                name: iv.name.clone(),
                type_name: iv.r#type.clone(),
                type_subtype: if is_current_object {
                    super::extract_object_name(owner, self.source)
                } else {
                    None
                },
                subtype_is_qualified: false,
                is_var: false,
                scope: VariableScope::TriggerImplicit,
                range: owner.range(),
            });
        }
    }

    /// Find the source table of the first object in the file that has one.
    /// Fallback for positions outside any object; scoped callers use
    /// [`source_table_of`].
    fn find_source_table(&self, root: Node<'a>) -> Option<String> {
        let mut cursor = root.walk();
        let found = root
            .children(&mut cursor)
            .filter(|child| child.kind() == "object_declaration")
            .find_map(|child| self.source_table_of(child));
        found
    }

    /// Find the source table name for a single table/page/report object node.
    ///
    /// For table objects, the source table is the object name itself.
    /// For page/report objects, infer it from the `SourceTable` property.
    fn source_table_of(&self, object: Node<'a>) -> Option<String> {
        let kind_node = object.child_by_field_name("kind")?;
        let kind = kind_node.kind();
        if kind == "kw_tableextension" {
            return crate::extension_target(object, self.source).map(|target| target.reference());
        }
        if kind == "kw_table" {
            let mut obj_cursor = object.walk();
            for c in object.children(&mut obj_cursor) {
                match c.kind() {
                    "identifier" | "quoted_identifier" | "name" | "name_or_keyword" => {
                        if let Ok(text) = c.utf8_text(self.source) {
                            let name = crate::clean_identifier(text);
                            if !name.is_empty() {
                                debug!(
                                    object_kind = kind,
                                    source_table = %name,
                                    "source_table_of: table object is its own source"
                                );
                                return Some(name);
                            }
                        }
                    }
                    _ => {}
                }
            }
        } else if let Some(body) = object.child_by_field_name("body") {
            let mut body_cursor = body.walk();
            for body_child in body.children(&mut body_cursor) {
                if body_child.kind() != "property_assignment" {
                    continue;
                }
                let Some(name_node) = body_child.child_by_field_name("name") else {
                    continue;
                };
                let Ok(name_text) = name_node.utf8_text(self.source) else {
                    continue;
                };
                if !name_text.eq_ignore_ascii_case("SourceTable") {
                    continue;
                }
                let Some(value_node) = body_child.child_by_field_name("value") else {
                    continue;
                };
                let Ok(value_text) = value_node.utf8_text(self.source) else {
                    continue;
                };
                let clean = crate::clean_identifier(value_text.trim().trim_matches('\''));
                if !clean.is_empty() {
                    debug!(
                        object_kind = kind,
                        source_table = %clean,
                        "source_table_of: found SourceTable property"
                    );
                    return Some(clean);
                }
            }
        }
        None
    }

    /// A data item is visible throughout its object, including its triggers.
    /// Traverse section headers, never procedure bodies, strings or comments.
    /// Its declaration is the name token, even in a nested or multiline header.
    fn collect_dataitem_vars(&self, object: Option<Node<'a>>, result: &mut Vec<VariableDecl>) {
        let mut nodes = vec![object.unwrap_or_else(|| self.tree.root_node())];
        while let Some(node) = nodes.pop() {
            match node.kind() {
                "source_file" | "object_body" => {}
                "object_declaration" => {
                    let relevant = node.child_by_field_name("kind").is_some_and(|kind| {
                        matches!(kind.kind(), "kw_report" | "kw_reportextension" | "kw_query")
                    });
                    if !relevant {
                        continue;
                    }
                }
                "object_section" => {
                    if let Some((name_node, table)) =
                        crate::binding::dataitem_declaration(node, self.source)
                    {
                        if let Some(name) = self.node_text_clean(name_node) {
                            result.push(VariableDecl {
                                name,
                                type_name: "Record".to_owned(),
                                type_subtype: Some(table),
                                subtype_is_qualified: false,
                                is_var: false,
                                scope: VariableScope::Global,
                                range: name_node.range(),
                            });
                        }
                    }
                }
                _ => continue,
            }
            let mut cursor = node.walk();
            let first = nodes.len();
            nodes.extend(node.named_children(&mut cursor).filter(|child| {
                matches!(
                    child.kind(),
                    "object_declaration" | "object_body" | "object_section"
                )
            }));
            nodes[first..].reverse();
        }
    }

    fn node_text_clean(&self, node: Node<'a>) -> Option<String> {
        super::node_text_clean(node, self.source)
    }
}

/// Whether `node` or a node under it is the `temporary` keyword token.
fn has_temporary_keyword(node: Node<'_>) -> bool {
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        if current.kind() == "kw_temporary" {
            return true;
        }
        let mut cursor = current.walk();
        stack.extend(current.children(&mut cursor));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AlParser;

    fn parse(src: &str) -> (Tree, String) {
        let mut parser = AlParser::new();
        let result = parser.parse(src);
        (result.tree, src.to_string())
    }

    #[test]
    fn option_type_preserves_its_members_instead_of_a_named_subtype() {
        let src = r#"codeunit 50101 Test
{
    procedure Send(Mode: Option Auto,"By Post")
    var
        Stage: Option Open,"A ""B""",Closed;
    begin
        Send(Mode);
    end;
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);
        let position = Position {
            line: 6,
            character: 9,
        };
        for (name, ty) in [
            ("Mode", r#"Option Auto,"By Post""#),
            ("Stage", r#"Option Open,"A ""B""",Closed"#),
        ] {
            let var = resolver.resolve_type(name, position).unwrap();
            assert_eq!(var.type_keyword(), "Option");
            assert_eq!(var.type_name, ty);
            assert_eq!(var.type_subtype, None);
        }
    }

    #[test]
    fn collection_dispatch_preserves_the_type_for_signature_help() {
        let (tree, source) = parse(
            r#"codeunit 50100 Example {
    procedure Run()
    var
        Items: List of [Integer];
        Labels: Dictionary of [Text, List of [Code[20]]];
    begin
        Items.Add(1);
    end;
}"#,
        );
        let resolver = TypeResolver::new(&tree, &source);
        let pos = Position {
            line: 6,
            character: 10,
        };
        let items = resolver.resolve_type("Items", pos).unwrap();
        let labels = resolver.resolve_type("Labels", pos).unwrap();
        assert_eq!(items.type_keyword(), "List");
        assert_eq!(items.type_name, "List of [Integer]");
        assert_eq!(labels.type_keyword(), "Dictionary");
        assert_eq!(
            collection_arguments(&labels.type_name),
            Some(("Dictionary", "Text", Some("List of [Code[20]]")))
        );
        assert_eq!(collection_arguments("ListPage of [Text]"), None);
    }

    /// AL escapes a `"` inside a quoted identifier by doubling it, so
    /// `"Cust ""Main"" Rec"` names `Cust "Main" Rec`. Every name extraction has
    /// to agree on that, or the lookup key never matches the declared name.
    #[test]
    fn resolves_a_name_containing_a_doubled_quote() {
        let src = "codeunit 50100 Test\n\
                   {\n\
                   \x20   procedure DoSomething()\n\
                   \x20   var\n\
                   \x20       \"Cust \"\"Main\"\" Rec\": Record Customer;\n\
                   \x20   begin\n\
                   \x20       \"Cust \"\"Main\"\" Rec\".Init();\n\
                   \x20   end;\n\
                   }\n";
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        let decl = resolver
            .resolve_type(
                r#"Cust "Main" Rec"#,
                Position {
                    line: 6,
                    character: 8,
                },
            )
            .expect("should resolve the unescaped name");

        assert_eq!(decl.name, r#"Cust "Main" Rec"#);
        assert_eq!(decl.type_name, "Record");
        assert_eq!(decl.type_subtype.as_deref(), Some("Customer"));
    }

    #[test]
    fn a_subtype_name_containing_a_doubled_quote_is_unescaped() {
        let src = "codeunit 50100 Test\n\
                   {\n\
                   \x20   procedure DoSomething()\n\
                   \x20   var\n\
                   \x20       Rec: Record \"Cust \"\"Main\"\" Table\";\n\
                   \x20   begin\n\
                   \x20       Rec.Init();\n\
                   \x20   end;\n\
                   }\n";
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        let decl = resolver
            .resolve_type(
                "Rec",
                Position {
                    line: 6,
                    character: 8,
                },
            )
            .expect("should resolve Rec");

        assert_eq!(decl.type_subtype.as_deref(), Some(r#"Cust "Main" Table"#));
    }

    #[test]
    fn test_resolve_local_variable() {
        let src = r#"codeunit 50100 Test
{
    procedure DoSomething()
    var
        MyVar: Integer;
    begin
        MyVar := 42;
    end;
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        let result = resolver.resolve_type(
            "MyVar",
            Position {
                line: 6,
                character: 8,
            },
        );
        assert!(result.is_some(), "Should resolve MyVar");
        let decl = result.unwrap();
        assert_eq!(decl.name, "MyVar");
        assert_eq!(decl.type_name, "Integer");
        assert_eq!(decl.type_subtype, None);
        assert!(!decl.is_var);
        assert_eq!(decl.scope, VariableScope::Local);
        assert_eq!(decl.range.start_point.row, 4);
    }

    #[test]
    fn test_resolve_record_subtype() {
        let src = r#"codeunit 50100 Test
{
    procedure DoSomething()
    var
        CustomerRec: Record "Customer";
    begin
        CustomerRec.Name := 'test';
    end;
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        let result = resolver.resolve_type(
            "CustomerRec",
            Position {
                line: 6,
                character: 8,
            },
        );
        assert!(result.is_some(), "Should resolve CustomerRec");
        let decl = result.unwrap();
        assert_eq!(decl.name, "CustomerRec");
        assert_eq!(decl.type_name, "Record");
        assert_eq!(decl.type_subtype, Some("Customer".to_string()));
        assert_eq!(decl.scope, VariableScope::Local);
    }

    #[test]
    fn test_resolve_parameter() {
        let src = r#"codeunit 50100 Test
{
    procedure DoSomething(var InputRec: Record "Sales Header"; LineNo: Integer)
    begin
        InputRec.Validate("No.");
    end;
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        let result = resolver.resolve_type(
            "InputRec",
            Position {
                line: 4,
                character: 8,
            },
        );
        assert!(result.is_some(), "Should resolve InputRec");
        let decl = result.unwrap();
        assert_eq!(decl.name, "InputRec");
        assert_eq!(decl.type_name, "Record");
        assert_eq!(decl.type_subtype, Some("Sales Header".to_string()));
        assert!(decl.is_var);
        assert_eq!(decl.scope, VariableScope::Parameter);
        assert_eq!(decl.range.start_point.column, 30);

        let result = resolver.resolve_type(
            "LineNo",
            Position {
                line: 4,
                character: 8,
            },
        );
        assert!(result.is_some(), "Should resolve LineNo");
        let decl = result.unwrap();
        assert_eq!(decl.name, "LineNo");
        assert_eq!(decl.type_name, "Integer");
        assert!(!decl.is_var);
        assert_eq!(decl.scope, VariableScope::Parameter);
    }

    #[test]
    fn test_resolve_global_variable() {
        let src = r#"codeunit 50100 Test
{
    var
        GlobalAmount: Decimal;

    procedure DoSomething()
    begin
        GlobalAmount := 100.0;
    end;
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        let result = resolver.resolve_type(
            "GlobalAmount",
            Position {
                line: 7,
                character: 8,
            },
        );
        assert!(result.is_some(), "Should resolve GlobalAmount");
        let decl = result.unwrap();
        assert_eq!(decl.name, "GlobalAmount");
        assert_eq!(decl.type_name, "Decimal");
        assert_eq!(decl.type_subtype, None);
        assert_eq!(decl.scope, VariableScope::Global);
        assert_eq!(decl.range.start_point.row, 3);
    }

    #[test]
    fn resolves_every_name_in_multi_name_local_and_global_declarations() {
        let src = r#"codeunit 50100 Test
{
    var
        GlobalFirst, GlobalSecond: Record Customer;

    procedure DoSomething()
    var
        LocalFirst, "Local Second": Integer;
    begin
        GlobalSecond.FindFirst();
        "Local Second" := 1;
    end;
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);
        let position = Position {
            line: 10,
            character: 8,
        };

        let global = resolver
            .resolve_type("GlobalSecond", position)
            .expect("second global name must resolve");
        assert_eq!(global.type_name, "Record");
        assert_eq!(global.type_subtype.as_deref(), Some("Customer"));
        assert_eq!(global.scope, VariableScope::Global);
        assert_eq!(
            &text[global.range.start_byte..global.range.end_byte],
            "GlobalSecond"
        );

        let local = resolver
            .resolve_type("Local Second", position)
            .expect("second quoted local name must resolve");
        assert_eq!(local.type_name, "Integer");
        assert_eq!(local.scope, VariableScope::Local);
        assert_eq!(
            &text[local.range.start_byte..local.range.end_byte],
            "\"Local Second\""
        );
    }

    #[test]
    fn test_resolve_no_match() {
        let src = r#"codeunit 50100 Test
{
    procedure DoSomething()
    var
        MyVar: Integer;
    begin
    end;
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        let result = resolver.resolve_type(
            "NonExistent",
            Position {
                line: 5,
                character: 8,
            },
        );
        assert!(result.is_none(), "Should not resolve NonExistent");
    }

    #[test]
    fn test_resolve_codeunit_subtype() {
        let src = r#"codeunit 50100 Test
{
    procedure DoSomething()
    var
        SalesPost: Codeunit "Sales-Post";
    begin
        SalesPost.Run();
    end;
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        let result = resolver.resolve_type(
            "SalesPost",
            Position {
                line: 6,
                character: 8,
            },
        );
        assert!(result.is_some(), "Should resolve SalesPost");
        let decl = result.unwrap();
        assert_eq!(decl.type_name, "Codeunit");
        assert_eq!(decl.type_subtype, Some("Sales-Post".to_string()));
    }

    #[test]
    fn test_variables_at_returns_all_visible() {
        let src = r#"codeunit 50100 Test
{
    var
        GlobalVar: Text;

    procedure DoSomething(Param1: Integer)
    var
        LocalVar: Boolean;
    begin
    end;
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        let vars = resolver.variables_at(Position {
            line: 8,
            character: 8,
        });
        let names: Vec<&str> = vars.iter().map(|v| v.name.as_str()).collect();

        assert!(
            names.contains(&"LocalVar"),
            "Should include LocalVar: {:?}",
            names
        );
        assert!(
            names.contains(&"Param1"),
            "Should include Param1: {:?}",
            names
        );
        assert!(
            names.contains(&"GlobalVar"),
            "Should include GlobalVar: {:?}",
            names
        );
    }

    #[test]
    fn test_case_insensitive_resolve() {
        let src = r#"codeunit 50100 Test
{
    procedure DoSomething()
    var
        myVar: Integer;
    begin
    end;
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        // AL is case-insensitive, so "MYVAR" should match "myVar"
        let result = resolver.resolve_type(
            "MYVAR",
            Position {
                line: 5,
                character: 8,
            },
        );
        assert!(result.is_some(), "Should resolve case-insensitively");
        assert_eq!(result.unwrap().name, "myVar");
    }

    #[test]
    fn test_trigger_implicit_vars_in_table() {
        let src = r#"table 50100 "My Table"
{
    fields
    {
        field(1; "No."; Code[20]) { }
    }

    trigger OnInsert()
    begin
        Rec.Validate("No.");
    end;
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        let result = resolver.resolve_type(
            "Rec",
            Position {
                line: 9,
                character: 8,
            },
        );
        assert!(result.is_some(), "Should resolve Rec in table trigger");
        let decl = result.unwrap();
        assert_eq!(decl.type_name, "Record");
        assert_eq!(decl.type_subtype, Some("My Table".to_string()));
        assert_eq!(decl.scope, VariableScope::TriggerImplicit);
    }

    #[test]
    fn test_resolve_dataitem_variable() {
        let src = r#"report 50200 "Test Report"
{
    dataset
    {
        dataitem(StagingRec; "Item Journal Staging")
        {
            trigger OnPreDataItem()
            begin
                StagingRec.ModifyAll(Status, StagingRec.Status::Posting, true);
            end;
        }
    }
    var
        APIHelper: Codeunit "IJL API Helper";
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        let result = resolver.resolve_type(
            "StagingRec",
            Position {
                line: 8,
                character: 16,
            },
        );
        assert!(
            result.is_some(),
            "Should resolve dataitem variable StagingRec. Available vars: {:?}",
            resolver
                .variables_at(Position {
                    line: 8,
                    character: 16
                })
                .iter()
                .map(|v| &v.name)
                .collect::<Vec<_>>()
        );
        let decl = result.unwrap();
        assert_eq!(decl.name, "StagingRec");
        assert_eq!(decl.type_name, "Record");
        assert_eq!(decl.type_subtype, Some("Item Journal Staging".to_string()));
    }

    #[test]
    fn dataitem_definition_uses_the_exact_token_and_ignores_comments() {
        let src = r#"report 50100 TestReport
{
    dataset
    {
        /* dataitem(NotReal; Customer) { } */
        dataitem (Main; Microsoft.Sales.Customer.Customer)
        {
            DataItem(
                "Line (A)";
                "Sales Line (Demo)")
            {
                trigger OnPreDataItem()
                begin
                    "Line (A)".FindFirst();
                end;
            }
        }
    }
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);
        let inside = Position {
            line: 13,
            character: 22,
        };
        assert!(resolver.resolve_type("NotReal", inside).is_none());
        let main = resolver.resolve_type("Main", inside).unwrap();
        assert_eq!(main.type_subtype.as_deref(), Some("Customer"));
        assert_eq!(&src[main.range.start_byte..main.range.end_byte], "Main");
        let line = resolver.resolve_type("Line (A)", inside).unwrap();
        assert_eq!(line.type_subtype.as_deref(), Some("Sales Line (Demo)"));
        assert_eq!(
            &src[line.range.start_byte..line.range.end_byte],
            "\"Line (A)\""
        );
        assert_eq!(line.range.start_point.row, 8);
    }

    #[test]
    fn test_resolve_dataitem_variable_nonstandard_casing() {
        let src = r#"report 50201 "Test Report"
{
    dataset
    {
        dataItem(StagingRec; "Item Journal Staging")
        {
            trigger OnPreDataItem()
            begin
                StagingRec.ModifyAll(Status, StagingRec.Status::Posting, true);
            end;
        }
    }
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        let result = resolver.resolve_type(
            "StagingRec",
            Position {
                line: 8,
                character: 16,
            },
        );
        assert!(
            result.is_some(),
            "Should resolve dataItem (mixed-case) variable StagingRec"
        );
        let decl = result.unwrap();
        assert_eq!(decl.name, "StagingRec");
        assert_eq!(decl.type_name, "Record");
        assert_eq!(decl.type_subtype, Some("Item Journal Staging".to_string()));
    }

    #[test]
    fn test_resolve_this_and_page_rec() {
        let src = r#"page 50100 "Customer List"
{
    SourceTable = Customer;

    var
        Helper: Codeunit "Sales-Post";

    procedure DoSomething()
    begin
        this.Helper.Run();
        Rec.Name := '';
    end;
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        let this_decl = resolver
            .resolve_type(
                "this",
                Position {
                    line: 9,
                    character: 8,
                },
            )
            .unwrap();
        assert_eq!(this_decl.scope, VariableScope::SelfImplicit);
        assert_eq!(this_decl.type_name, "Page");
        assert_eq!(this_decl.type_subtype, Some("Customer List".to_string()));

        let rec_decl = resolver
            .resolve_type(
                "Rec",
                Position {
                    line: 10,
                    character: 8,
                },
            )
            .unwrap();
        assert_eq!(rec_decl.type_name, "Record");
        assert_eq!(rec_decl.type_subtype, Some("Customer".to_string()));
    }

    #[test]
    fn member_scopes_share_object_variables_without_sharing_locals() {
        let source = r#"codeunit 50100 Posting
{
    var
        Entry: Record Customer;

    procedure First()
    var
        Entry: Integer;
    begin
        Entry := 1;
    end;

    procedure Second()
    begin
        Entry.FindFirst();
    end;
}"#;
        let (tree, text) = parse(source);
        let resolver = TypeResolver::new(&tree, &text);
        let first = Position {
            line: 9,
            character: 8,
        };
        let second = Position {
            line: 14,
            character: 8,
        };
        assert_eq!(
            resolver.resolve_type("Entry", first).unwrap().type_name,
            "Integer"
        );
        assert_eq!(
            resolver.resolve_type("Entry", second).unwrap().type_name,
            "Record"
        );
        let a = resolver.scoped_variables(first);
        let b = resolver.scoped_variables(second);
        assert!(!Rc::ptr_eq(&a, &b));
        assert!(Rc::ptr_eq(&a.shared, &b.shared));
        let after = source.replace("Record Customer", "Codeunit Posting");
        let (tree, text) = parse(&after);
        let next = TypeResolver::new(&tree, &text);
        assert_eq!(
            next.resolve_type("Entry", second).unwrap().type_name,
            "Codeunit"
        );
    }

    #[test]
    fn adjacent_objects_use_the_full_position_for_variable_scope() {
        let src = concat!(
            "table 50100 Orders { fields { field(1; Flag; Boolean) {} } var Shared: Date; } ",
            "/* 📦📦 */ codeunit 50101 Flags { var Shared: Boolean; ",
            "procedure Test() begin Shared := true; end; }",
        );
        let (tree, text) = parse(src);
        assert!(!tree.root_node().has_error());
        let resolver = TypeResolver::new(&tree, &text);
        let at = |needle: &str| Position {
            line: 0,
            character: src[..src.find(needle).unwrap()].encode_utf16().count() as u32,
        };
        let first = at("Shared: Date");
        let second = at("Shared :=");
        assert_eq!(
            resolver.resolve_type("Shared", first).unwrap().type_name,
            "Date"
        );
        assert_eq!(
            resolver.resolve_type("Shared", second).unwrap().type_name,
            "Boolean"
        );
        assert_eq!(
            resolver
                .resolve_type("this", second)
                .unwrap()
                .type_subtype
                .as_deref(),
            Some("Flags")
        );
        assert!(resolver.resolve_type("Rec", second).is_none());
        assert_eq!(
            resolver
                .resolve_type("Rec", first)
                .unwrap()
                .type_subtype
                .as_deref(),
            Some("Orders")
        );
    }

    #[test]
    fn multi_object_file_scopes_globals_and_rec_to_the_enclosing_object() {
        let src = r#"table 50100 MyTable
{
    fields
    {
        field(1; "No."; Code[20]) { }
    }

    var
        TableGlobal: Integer;

    procedure TableProc()
    begin
        TableGlobal := 1;
    end;
}

codeunit 50101 MyCodeunit
{
    var
        CuGlobal: Integer;

    procedure CuProc()
    begin
        CuGlobal := 2;
    end;
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        // Inside the codeunit's procedure body (line of `CuGlobal := 2;`).
        let cu_pos = Position {
            line: 23,
            character: 8,
        };
        let cu = resolver
            .resolve_type("CuGlobal", cu_pos)
            .expect("codeunit global resolves in its own object");
        assert_eq!(cu.scope, VariableScope::Global);

        assert!(
            resolver.resolve_type("TableGlobal", cu_pos).is_none(),
            "the table's global must not leak into the codeunit"
        );
        assert!(
            resolver.resolve_type("Rec", cu_pos).is_none(),
            "a codeunit has no Rec even when a table shares the file"
        );

        // Inside the table's procedure body (line of `TableGlobal := 1;`).
        let table_pos = Position {
            line: 12,
            character: 8,
        };
        let table_global = resolver
            .resolve_type("TableGlobal", table_pos)
            .expect("table global resolves in its own object");
        assert_eq!(table_global.scope, VariableScope::Global);
        let rec = resolver
            .resolve_type("Rec", table_pos)
            .expect("Rec resolves inside the table");
        assert_eq!(rec.type_name, "Record");
        assert_eq!(rec.type_subtype, Some("MyTable".to_string()));
        assert!(
            resolver.resolve_type("CuGlobal", table_pos).is_none(),
            "the codeunit's global must not leak into the table"
        );
    }

    #[test]
    fn multi_object_file_scopes_this_and_dataitem_vars_to_the_enclosing_object() {
        let src = r#"report 50100 FirstReport
{
    dataset
    {
        dataitem(CustItem; Customer)
        {
        }
    }
}

codeunit 50101 SecondUnit
{
    procedure DoSomething()
    begin
    end;
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        // Inside the codeunit's procedure body.
        let cu_pos = Position {
            line: 14,
            character: 4,
        };
        assert!(
            resolver.resolve_type("CustItem", cu_pos).is_none(),
            "the report's dataitem variable must not leak into the codeunit"
        );
        let this_decl = resolver
            .resolve_type("this", cu_pos)
            .expect("this resolves inside the codeunit");
        assert_eq!(this_decl.scope, VariableScope::SelfImplicit);
        assert_eq!(this_decl.type_name, "Codeunit");
        assert_eq!(
            this_decl.type_subtype,
            Some("SecondUnit".to_string()),
            "this must name the enclosing object, not the file's first object"
        );

        // Inside the report both still resolve to the report's own bindings.
        let report_pos = Position {
            line: 4,
            character: 8,
        };
        let dataitem = resolver
            .resolve_type("CustItem", report_pos)
            .expect("dataitem variable resolves inside its own report");
        assert_eq!(dataitem.type_name, "Record");
        assert_eq!(dataitem.type_subtype, Some("Customer".to_string()));
        let report_this = resolver
            .resolve_type("this", report_pos)
            .expect("this resolves inside the report");
        assert_eq!(report_this.type_subtype, Some("FirstReport".to_string()));
    }

    #[test]
    fn rec_in_tableextension_resolves_to_extended_table() {
        let src = r#"tableextension 50100 "My Ext" extends Customer
{
    procedure DoSomething()
    begin
        Rec.Name := '';
    end;
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        let rec = resolver
            .resolve_type(
                "Rec",
                Position {
                    line: 4,
                    character: 8,
                },
            )
            .expect("Rec resolves inside the tableextension");
        assert_eq!(rec.type_name, "Record");
        assert_eq!(
            rec.type_subtype,
            Some("Customer".to_string()),
            "Rec must bind to the extended table, not the extension's own name"
        );
    }

    #[test]
    fn rec_in_tableextension_with_quoted_extends_target() {
        let src = r#"tableextension 50101 MyExt2 extends "Sales Header"
{
    procedure DoSomething()
    begin
    end;
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        let rec = resolver
            .resolve_type(
                "Rec",
                Position {
                    line: 3,
                    character: 4,
                },
            )
            .expect("Rec resolves inside the tableextension");
        assert_eq!(rec.type_subtype, Some("Sales Header".to_string()));
    }

    #[test]
    fn test_resolve_local_var_in_action_trigger() {
        let src = r#"page 50100 "Staging List"
{
    SourceTable = "Item Journal Staging";

    actions
    {
        area(Processing)
        {
            action(RunPrecheck)
            {
                Caption = 'Run Precheck';

                trigger OnAction()
                var
                    StagingRec: Record "Item Journal Staging";
                    ProcessReport: Report "IJL Process Staging";
                begin
                    CurrPage.SetSelectionFilter(StagingRec);
                    ProcessReport.SetAction(ActionType::Precheck);
                end;
            }
        }
    }
}"#;
        let (tree, text) = parse(src);
        let resolver = TypeResolver::new(&tree, &text);

        let pos = Position {
            line: 18,
            character: 20,
        };

        let all_vars = resolver.variables_at(pos);
        let names: Vec<&str> = all_vars.iter().map(|v| v.name.as_str()).collect();

        let result = resolver.resolve_type("ProcessReport", pos);
        assert!(
            result.is_some(),
            "Should resolve ProcessReport in action trigger. Available vars: {:?}",
            names
        );
        let decl = result.unwrap();
        assert_eq!(decl.name, "ProcessReport");
        assert_eq!(decl.type_name, "Report");
        assert_eq!(decl.type_subtype, Some("IJL Process Staging".to_string()));
        assert_eq!(decl.scope, VariableScope::Local);
    }
}
