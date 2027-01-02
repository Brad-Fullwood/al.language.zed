//! Go-to-definition query.

use std::collections::HashMap;

use al_symbols::SymbolEntry;
use al_syntax::IdentifierText;
use url::Url;

use super::{Location, Position, Range};
use crate::resolution::calls::{select_overload, Ambiguous, CallSyntax, ProcedureLookup};
use crate::resolution::{self, ResolvedMemberKind};
use al_workspace::{Workspace, WorkspaceStateError};

pub fn definition(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Result<Option<Vec<Location>>, WorkspaceStateError> {
    lookup_definition(workspace, uri, position, true)
}

// Rename binds subscriber strings independently of editor navigation.
pub(super) fn binding_definition(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Result<Option<Vec<Location>>, WorkspaceStateError> {
    lookup_definition(workspace, uri, position, false)
}

fn lookup_definition(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
    navigate: bool,
) -> Result<Option<Vec<Location>>, WorkspaceStateError> {
    let Some((text, tree)) = super::binding::binding_source(workspace, uri) else {
        return Ok(None);
    };

    let Some(node) = al_syntax::find_node_at_position(&tree, &text, position.into()) else {
        return Ok(None);
    };
    if navigate && node.kind() == "string" {
        return Ok(
            subscriber_binding(workspace, uri, node, &tree, &text).and_then(|(target, _)| {
                match target {
                    SubscriberTarget::Source(location) => Some(vec![location]),
                    SubscriberTarget::External(_) => None,
                }
            }),
        );
    }
    let mut file = DefinitionSource::single(&tree, &text);
    definition_at(workspace, uri, &mut file, node, position)
}

/// The tree, declarations and scopes used by a definition lookup. A batch of
/// references belongs to one immutable file snapshot. Sharing its type resolver
/// and its per-object field and procedure indexes avoids walking every
/// member once per call site.
pub(super) struct DefinitionSource<'tree> {
    pub(super) tree: &'tree tree_sitter::Tree,
    pub(super) text: &'tree str,
    resolver: al_syntax::TypeResolver<'tree>,
    by_object: Option<HashMap<usize, ObjectBindings<'tree>>>,
    require_member_binding: bool,
}

type ProcedureNames<'tree> = HashMap<String, Vec<tree_sitter::Node<'tree>>>;

#[derive(Default)]
struct ObjectBindings<'tree> {
    procedures: Option<ProcedureNames<'tree>>,
    fields: Option<HashMap<String, Range>>,
}

impl<'tree> DefinitionSource<'tree> {
    fn single(tree: &'tree tree_sitter::Tree, text: &'tree str) -> Self {
        Self {
            tree,
            text,
            resolver: al_syntax::TypeResolver::new(tree, text),
            by_object: None,
            require_member_binding: false,
        }
    }

    pub(super) fn batch(tree: &'tree tree_sitter::Tree, text: &'tree str) -> Self {
        Self {
            by_object: Some(Default::default()),
            ..Self::single(tree, text)
        }
    }

    /// Package callers can only establish use of a workspace member through
    /// a resolved receiver. Navigation's last-resort procedure name search
    /// would count an unrelated bare call as a use of the first match.
    pub(super) fn bound_members(tree: &'tree tree_sitter::Tree, text: &'tree str) -> Self {
        Self {
            require_member_binding: true,
            ..Self::batch(tree, text)
        }
    }

    fn local_field(&mut self, object: tree_sitter::Node<'tree>, target: &str) -> Option<Range> {
        let Some(scopes) = &mut self.by_object else {
            return resolution::find_field_under(self.text, object, target).map(|(_, range)| range);
        };
        scopes
            .entry(object.id())
            .or_default()
            .fields
            .get_or_insert_with(|| resolution::fields::field_ranges_under(self.text, object))
            .get(&target.identifier_key())
            .copied()
    }

    /// The overloads visible at a position in a batch query. A missing
    /// batch table selects the single-lookup path. An empty slice means
    /// the table has no declaration of this name in the enclosing object.
    pub(super) fn batch_procedures(
        &mut self,
        target: &str,
        at: tree_sitter::Node<'tree>,
    ) -> Option<&[tree_sitter::Node<'tree>]> {
        self.by_object.as_ref()?;
        self.procedures_in(procedure_scope(self.tree, at), target)
    }

    /// A tree walk already knows the enclosing object of a direct call.
    /// Parentheses rule out values and an unambiguous method needs no
    /// argument count. Leave every other shape to the ordinary binder.
    pub(super) fn direct_call(
        &mut self,
        node: tree_sitter::Node<'tree>,
        ancestors: &[tree_sitter::Node<'tree>],
    ) -> Option<tree_sitter::Range> {
        let [outer @ .., postfix, primary, name] = ancestors else {
            return None;
        };
        if node.kind() != "identifier"
            || name.kind() != "name"
            || primary.kind() != "primary_expression"
            || primary.byte_range() != node.byte_range()
            || postfix.kind() != "postfix_expression"
            || postfix.has_error()
            || postfix.child(0)? != *primary
            || postfix.child(1)?.kind() != "call_suffix"
        {
            return None;
        }
        let mut in_block = false;
        let object = outer.iter().rev().find(|n| match n.kind() {
            "begin_end_block" => {
                in_block = true;
                false
            }
            "with_statement" | "object_declaration" => true,
            _ => false,
        })?;
        if !in_block || object.kind() != "object_declaration" {
            return None;
        }
        let target = node.utf8_text(self.text.as_bytes()).ok()?;
        let [only] = self.procedures_in(*object, target)? else {
            return None;
        };
        Some(only.range())
    }

    fn procedures_in(
        &mut self,
        root: tree_sitter::Node<'tree>,
        target: &str,
    ) -> Option<&[tree_sitter::Node<'tree>]> {
        let source = self.text.as_bytes();
        let scopes = self.by_object.as_mut()?;
        let members = scopes
            .entry(root.id())
            .or_default()
            .procedures
            .get_or_insert_with(|| {
                let mut names = ProcedureNames::default();
                visit_procedure_names(root, source, |key, name| {
                    names.entry(key.identifier_key()).or_default().push(name);
                });
                names
            });
        Some(
            members
                .get(&target.identifier_key())
                .map_or(&[], Vec::as_slice),
        )
    }

    fn local_procedure(
        &mut self,
        target: &str,
        at: tree_sitter::Node<'tree>,
        arguments: Option<usize>,
    ) -> Result<Option<tree_sitter::Range>, Ambiguous> {
        let Some(candidates) = self.batch_procedures(target, at) else {
            return find_same_file_procedure_decl(
                self.tree,
                self.text.as_bytes(),
                target,
                at,
                arguments,
            );
        };
        Ok(select_overload(
            candidates.iter().copied(),
            ProcedureLookup::Call(arguments),
            false,
            |name| name.parent(),
        )?
        .map(|name| name.range()))
    }
}

pub(super) fn definition_at<'tree>(
    workspace: &Workspace,
    uri: &Url,
    file: &mut DefinitionSource<'tree>,
    node: tree_sitter::Node<'tree>,
    position: Position,
) -> Result<Option<Vec<Location>>, WorkspaceStateError> {
    let text = file.text;
    let source = text.as_bytes();
    let Some(clean_name) = super::node_clean_name(node, source) else {
        return Ok(None);
    };
    let clean_name = clean_name.as_str();
    if let Some(site) = resolution::page_actions::site(node, source) {
        return Ok(site
            .resolve(workspace, uri, text, clean_name)
            .map(|location| vec![location]));
    }
    if resolution::calls::is_recovered_call(node) {
        return Ok(None);
    }
    // A field's own name is its declaration even when another field,
    // variable or package object has the same spelling.
    if let Some(field) = resolution::field_header_at(text, node) {
        return Ok(Some(vec![Location {
            uri: uri.clone(),
            range: field.range,
        }]));
    }
    if let Some(reference) = type_reference_at(node, source) {
        return Ok(object_location(
            workspace,
            reference.resolve(workspace, uri, clean_name),
        ));
    }
    let call = CallSyntax::at(node);
    let arguments = call.argument_count();

    match resolution::access_target(
        workspace,
        uri,
        text,
        file.tree,
        &file.resolver,
        node,
        position,
    )? {
        Some(
            resolution::AccessTarget::SectionName | resolution::AccessTarget::UnresolvedReceiver,
        ) => return Ok(None),
        Some(resolution::AccessTarget::Member {
            receiver,
            name,
            via,
        }) => {
            let local_source = via.allows_local_source();
            if let Some(member) =
                via.resolve(workspace, uri, &receiver, &name, arguments, position)?
            {
                match member.kind {
                    ResolvedMemberKind::Variable {
                        range: Some(range), ..
                    }
                    | ResolvedMemberKind::Procedure {
                        range: Some(range), ..
                    }
                    | ResolvedMemberKind::Field { range: Some(range) }
                    | ResolvedMemberKind::EnumValue { range: Some(range) } => {
                        return Ok(Some(vec![Location {
                            uri: member.uri.unwrap_or_else(|| uri.clone()),
                            range,
                        }]));
                    }
                    _ => {
                        if let Some(entry) = find_package_entry_for_type(
                            workspace,
                            uri,
                            &receiver.type_name,
                            receiver.type_subtype.as_deref(),
                        ) {
                            if let Some((file_uri, range)) =
                                super::get_or_create_virtual_file(workspace, &entry, Some(&name))
                            {
                                return Ok(Some(vec![Location {
                                    uri: file_uri,
                                    range,
                                }]));
                            }
                        }
                    }
                }
            }
            // The receiver is a known object and the member is not one of
            // its own. The name-only stages below would jump to any
            // same-named procedure in the workspace: `Cust.Refresh()` on a
            // record landed on a page extension's `Refresh`.
            if !local_source
                && receiver.type_subtype.is_some()
                && is_object_type(&receiver.type_name)
            {
                return Ok(None);
            }
        }
        None => {}
    }

    if file.require_member_binding {
        return Ok(None);
    }

    // An enum value's own name in its header is that value. The object-name
    // stage below would bind `value(15; "Bank Deposits")` to a page of the
    // same name.
    if let Some((name, _)) = enum_value_header_at(node) {
        return Ok(Some(vec![Location {
            uri: uri.clone(),
            range: al_syntax::ts_range_to_syntax(&name.range(), source).into(),
        }]));
    }

    if let Some(keyword) = object_scope_keyword(text, node.start_byte()) {
        let target = resolution::workspace_objects::declared_object(
            workspace, uri, clean_name, &keyword, None,
        );
        return Ok(object_location(workspace, target));
    }
    let looks_like_object_name = node.kind() == "quoted_identifier"
        || clean_name.contains(' ')
        || is_object_modifier_target(node);
    if looks_like_object_name && !call.is_explicit() {
        if let Some((obj_uri, range)) =
            resolution::resolve_workspace_object_definition(workspace, clean_name)
        {
            return Ok(Some(vec![Location {
                uri: obj_uri,
                range,
            }]));
        }
        // A pseudo-enum the loader made from an Option field is no declared
        // object. A field or variable of that name is found further down.
        let pkg_entries = workspace.symbols.get_by_name(clean_name);
        if let Some(entry) = pkg_entries
            .into_iter()
            .find(|e| !e.kind.is_extension() && !e.synthetic)
        {
            if let Some((file_uri, range)) =
                super::get_or_create_virtual_file(workspace, &entry, None)
            {
                return Ok(Some(vec![Location {
                    uri: file_uri,
                    range,
                }]));
            }
        }
    }

    // An explicit call skips variables, including same-named parameters
    // and named return values. A bare read can still denote the variable.
    if !call.is_explicit() {
        let resolver = &file.resolver;
        if let Some(decl) = resolver.resolve_type(clean_name, position.into()) {
            let def_range: Range =
                al_syntax::ts_range_to_syntax(&decl.range, text.as_bytes()).into();
            if def_range.start != position {
                return Ok(Some(vec![Location {
                    uri: uri.clone(),
                    range: def_range,
                }]));
            }
        }
    }

    let Ok(local) = file.local_procedure(clean_name, node, arguments) else {
        return Ok(None);
    };
    if let Some(decl_range) = local {
        let def_range: Range = al_syntax::ts_range_to_syntax(&decl_range, source).into();
        if def_range.start != position {
            return Ok(Some(vec![Location {
                uri: uri.clone(),
                range: def_range,
            }]));
        }
    }

    // Within a table the object's own methods precede its fields. A
    // field declaration still identifies itself via field_header_at.
    if let Some(object) = enclosing_record_object(node) {
        if let Some(def_range) = file.local_field(object, clean_name) {
            if def_range.start != position {
                return Ok(Some(vec![Location {
                    uri: uri.clone(),
                    range: def_range,
                }]));
            }
        }
    }

    let current_path = uri.to_file_path().ok();

    let object_owner = match current_path.as_deref() {
        Some(from) => workspace.file_index.object_path_near(clean_name, from),
        None => workspace.file_index.object_path(clean_name),
    };
    if let Some(file_path) = object_owner {
        let is_current = current_path.as_ref().is_some_and(|cp| *cp == file_path);
        if !is_current {
            // The declaration named `clean_name`, not the file's first
            // object: a file can declare a table and then a codeunit.
            if let Some(obj_info) = workspace
                .file_index
                .object_info_named(&file_path, clean_name, None)
            {
                if let Some(file_text_entry) = workspace.file_index.files.get(&file_path) {
                    if let Ok(file_uri) = Url::from_file_path(&file_path) {
                        return Ok(Some(vec![Location {
                            uri: file_uri,
                            range: al_syntax::ts_range_to_syntax(
                                &obj_info.range,
                                file_text_entry.value().as_bytes(),
                            )
                            .into(),
                        }]));
                    }
                }
            }
        }
    }

    if let Some(proc_entries) = workspace.file_index.lookup_procedures(clean_name) {
        for info in &proc_entries {
            if current_path.as_ref() == Some(&info.file) {
                continue;
            }
            if let Ok(file_uri) = Url::from_file_path(&info.file) {
                return Ok(Some(vec![Location {
                    uri: file_uri,
                    range: info.selection_range.into(),
                }]));
            }
        }
    }

    let symbols = workspace.symbols.get_by_name(clean_name);
    if let Some(entry) = symbols.into_iter().find(|e| !e.kind.is_extension()) {
        if let Some((file_uri, range)) = super::get_or_create_virtual_file(workspace, &entry, None)
        {
            return Ok(Some(vec![Location {
                uri: file_uri,
                range,
            }]));
        }
    }

    // A second occurrence is not evidence of a declaration. Rename and
    // references share this result, including during an incomplete edit.
    Ok(None)
}

pub(super) enum SubscriberTarget {
    Source(Location),
    External(ExternalEvent),
}

/// A platform or package event can have subscribers but no source location.
/// The event name is compared by the reference walk, separately from its owner.
#[derive(PartialEq, Eq)]
pub(super) struct ExternalEvent {
    kind: al_symbols::ObjectKind,
    namespace: String,
    object: String,
    id: Option<i64>,
    element: String,
}

/// Resolve a subscriber literal in either direction. The lens lookup by
/// short name alone cannot distinguish namespace or numeric-ID namesakes.
pub(super) fn subscriber_binding(
    workspace: &Workspace,
    uri: &Url,
    node: tree_sitter::Node<'_>,
    tree: &tree_sitter::Tree,
    text: &str,
) -> Option<(SubscriberTarget, String)> {
    use resolution::workspace_objects::{declared_namespace, visible_namespace};
    let attribute = ancestor_of_kind(node, "attribute")?;
    let subscriber = al_syntax::event_subscriber_attribute(attribute, text.as_bytes())?;
    let event = subscriber.event?;
    if event.range != node.range() || event.name.is_empty() {
        return None;
    }
    let kind = subscriber
        .object_type
        .parse::<al_symbols::ObjectKind>()
        .ok()?;
    let selector = subscriber.object?;
    let index = &workspace.file_index;
    let (mut paths, namespace, packages) = if let Some(id) = selector.numeric_id {
        let paths = index
            .object_infos
            .iter()
            .filter(|infos| {
                infos.value().iter().any(|info| {
                    info.id == Some(id) && info.kind.eq_ignore_ascii_case(kind.al_keyword())
                })
            })
            .map(|infos| infos.key().clone())
            .collect::<Vec<_>>();
        (
            paths,
            None,
            workspace.symbols.get_by_id(kind, i32::try_from(id).ok()?),
        )
    } else {
        let namespace = selector_namespace(attribute, text.as_bytes(), &selector, kind)?;
        (
            index.object_paths(&selector.name),
            namespace,
            workspace.symbols.get_by_name(&selector.name),
        )
    };
    // The insight graph's platform list is private. Limit the no-declaration
    // fallback to table trigger events, never arbitrary missing procedures.
    let platform = kind == al_symbols::ObjectKind::Table
        && matches!(
            event.name.identifier_key().as_str(),
            "onafterinsertevent"
                | "onbeforeinsertevent"
                | "onaftermodifyevent"
                | "onbeforemodifyevent"
                | "onafterdeleteevent"
                | "onbeforedeleteevent"
                | "onafterrenameevent"
                | "onbeforerenameevent"
                | "onaftervalidateevent"
                | "onbeforevalidateevent"
        );
    let external = |ns: &str, name: &str, id| {
        SubscriberTarget::External(ExternalEvent {
            kind,
            namespace: ns.identifier_key(),
            object: name.identifier_key(),
            id,
            element: subscriber
                .element
                .as_ref()
                .map(|arg| arg.name.identifier_key())
                .unwrap_or_default(),
        })
    };
    // Choose the owner before accepting its event. An ordinary method or
    // absent event on the visible owner must shadow namesakes elsewhere.
    let mut candidates = Vec::new();
    for entry in packages.iter().filter(|entry| {
        entry.kind == kind && !al_symbols::source_availability::is_workspace_package(&entry.package)
    }) {
        let mut methods = entry
            .methods
            .iter()
            .filter(|method| method.name.is_identifier(&event.name));
        let published = match methods.next() {
            Some(method) => {
                methods.next().is_none()
                    && method
                        .attributes
                        .iter()
                        .any(|attr| al_symbols::EventType::from_attribute(&attr.name).is_some())
            }
            None => platform,
        };
        candidates.push((
            entry.namespace.clone(),
            published.then(|| external(&entry.namespace, &entry.name, Some(i64::from(entry.id)))),
        ));
    }
    // An open document can declare its own publisher before indexing.
    if let Ok(path) = uri.to_file_path() {
        paths.push(path);
    }
    paths.sort_unstable();
    paths.dedup();
    for path in paths {
        let owner = Url::from_file_path(path).ok()?;
        // Embedded subscribers are parsed for this request only. Their
        // virtual files need not be open or indexed in the workspace.
        let bound;
        let (source, tree) = if owner == *uri {
            (text, tree)
        } else {
            bound = super::binding::binding_source(workspace, &owner)?;
            (bound.0.as_str(), &bound.1)
        };
        for info in al_syntax::find_object_declarations(tree, source) {
            let matches_selector = match selector.numeric_id {
                Some(id) => info.id == Some(id),
                None => info.name.is_identifier(&selector.name),
            };
            if !matches_selector || !info.kind.eq_ignore_ascii_case(kind.al_keyword()) {
                continue;
            }
            let symbols = super::source_symbols(workspace, &owner, tree, source);
            let ns = declared_namespace(&symbols).unwrap_or_default();
            let root = tree
                .root_node()
                .descendant_for_byte_range(info.range.start_byte, info.range.end_byte)?;
            let mut names = Vec::new();
            visit_procedure_names(root, source.as_bytes(), |value, name| {
                if value.is_identifier(&event.name) {
                    names.push(name);
                }
            });
            let target = match names.as_slice() {
                [] if platform => Some(external(ns, &info.name, info.id)),
                [name]
                    if matches!(
                        super::events::event_role_at_node(source, *name),
                        Some(super::events::EventRole::Publisher { .. })
                    ) =>
                {
                    Some(SubscriberTarget::Source(Location {
                        uri: owner.clone(),
                        range: al_syntax::ts_range_to_syntax(&name.range(), source.as_bytes())
                            .into(),
                    }))
                }
                _ => None,
            };
            candidates.push((ns.to_owned(), target));
        }
    }
    if candidates.is_empty() && platform && selector.numeric_id.is_none() {
        // With no object metadata, never infer an ID or bridge an unknown
        // import. Only identical selectors in the same scope can agree.
        let symbols = super::source_symbols(workspace, uri, tree, text);
        let scope = match namespace {
            Some(ns) => ns,
            None => {
                if symbols.iter().any(|symbol| {
                    symbol
                        .detail
                        .as_deref()
                        .is_some_and(|detail| detail.eq_ignore_ascii_case("using"))
                }) {
                    return None;
                }
                declared_namespace(&symbols).unwrap_or_default().to_owned()
            }
        };
        return Some((external(&scope, &selector.name, None), event.name));
    }
    if let Some(ns) = namespace {
        candidates.retain(|(owner, _)| owner.is_identifier(&ns));
    } else if selector.numeric_id.is_none() && candidates.len() > 1 {
        let symbols = super::source_symbols(workspace, uri, tree, text);
        let ns = visible_namespace(&symbols, candidates.iter().map(|(owner, _)| owner.as_str()))?;
        candidates.retain(|(owner, _)| owner.is_identifier(ns));
    }
    if candidates.len() != 1 {
        return None;
    }
    Some((candidates.pop()?.1?, event.name))
}

/// The syntax API supplies the final object token. Read the grammar's
/// suffixes to retain the scope and namespace, including quoted dots.
fn selector_namespace(
    attribute: tree_sitter::Node<'_>,
    source: &[u8],
    selector: &al_syntax::SubscriberArgument,
    kind: al_symbols::ObjectKind,
) -> Option<Option<String>> {
    let token =
        attribute.descendant_for_byte_range(selector.range.start_byte, selector.range.end_byte)?;
    let expression = ancestor_of_kind(token, "postfix_expression")?;
    if expression.end_byte() != selector.range.end_byte {
        return None;
    }
    let mut cursor = expression.walk();
    let mut parts = expression
        .named_children(&mut cursor)
        .filter(|part| !part.is_extra());
    let scope = parts.next()?.utf8_text(source).ok()?;
    if !scope.eq_ignore_ascii_case(kind.al_keyword())
        && !(kind == al_symbols::ObjectKind::Table && scope.eq_ignore_ascii_case("Database"))
    {
        return None;
    }
    let mut namespace = Vec::new();
    for (i, suffix) in parts.enumerate() {
        let expected = if i == 0 {
            "scope_suffix"
        } else {
            "member_suffix"
        };
        if suffix.kind() != expected {
            return None;
        }
        let member = suffix.child_by_field_name("member")?;
        if member.range() == selector.range {
            return Some((!namespace.is_empty()).then(|| namespace.join(".")));
        }
        namespace.push(member.utf8_text(source).ok()?);
    }
    None
}

/// Whether `type_name` (`Record`, `Codeunit`, ...) is a type whose subtype
/// names an AL object with its own members.
pub(super) fn is_object_type(type_name: &str) -> bool {
    [
        "record",
        "codeunit",
        "page",
        "report",
        "query",
        "xmlport",
        "enum",
        "interface",
        "testpage",
        "testrequestpage",
    ]
    .iter()
    .any(|object_type| type_name.eq_ignore_ascii_case(object_type))
}

/// The `table` or `tableextension` declaration whose member body holds `node`,
/// when a bare name there means one of that object's own fields.
///
/// Returns `None` outside a member body (a field header names its own field,
/// and a property value is not an expression), inside a `type_reference` (the
/// subtype `Customer` in `Record Customer` is an object, not a field), and for
/// any object kind without an implicit `Rec`.
pub(super) fn enclosing_record_object(
    node: tree_sitter::Node<'_>,
) -> Option<tree_sitter::Node<'_>> {
    let mut in_member = false;
    let mut current = Some(node);
    while let Some(n) = current {
        match n.kind() {
            "type_reference" => return None,
            "procedure_declaration" | "trigger_declaration" | "event_procedure_declaration" => {
                in_member = true;
            }
            "object_declaration" => {
                if !in_member {
                    return None;
                }
                let kind = n.child_by_field_name("kind")?.kind();
                return matches!(kind, "kw_table" | "kw_tableextension").then_some(n);
            }
            _ => {}
        }
        current = n.parent();
    }
    None
}

/// The name node of the enum value whose header holds `node`, with the
/// enclosing enum or enum extension declaration.
pub(super) fn enum_value_header_at(
    node: tree_sitter::Node<'_>,
) -> Option<(tree_sitter::Node<'_>, tree_sitter::Node<'_>)> {
    let value = ancestor_of_kind(node, "enum_value_declaration")?;
    let name = value.child_by_field_name("name")?;
    if node.start_byte() < name.start_byte() || name.end_byte() < node.end_byte() {
        return None;
    }
    Some((name, ancestor_of_kind(value, "object_declaration")?))
}

fn ancestor_of_kind<'tree>(
    node: tree_sitter::Node<'tree>,
    kind: &str,
) -> Option<tree_sitter::Node<'tree>> {
    let mut current = node.parent();
    while let Some(n) = current {
        if n.kind() == kind {
            return Some(n);
        }
        current = n.parent();
    }
    None
}

/// The object type before `::` of an object name that starts at `byte`:
/// `Codeunit` in `Codeunit::Foo`, `Record` in `Database::Foo`.
pub(super) fn object_scope_keyword(text: &str, byte: usize) -> Option<String> {
    if !text.get(..byte)?.trim_end().ends_with("::") {
        return None;
    }
    let scope = super::binding::qualifier_before(text, byte);
    if scope.eq_ignore_ascii_case("database") {
        return Some("Record".to_string());
    }
    is_object_type(&scope).then_some(scope)
}

fn object_location(
    workspace: &Workspace,
    target: Option<resolution::ObjectTarget>,
) -> Option<Vec<Location>> {
    let (uri, range) = match target? {
        resolution::ObjectTarget::Source { path, info, .. } => {
            let file = workspace.file_index.cached_parse_entry(&path)?;
            (
                Url::from_file_path(path).ok()?,
                al_syntax::ts_range_to_syntax(&info.range, file.0.as_bytes()).into(),
            )
        }
        resolution::ObjectTarget::Package(entry) => {
            super::get_or_create_virtual_file(workspace, &entry, None)?
        }
    };
    Some(vec![Location { uri, range }])
}

/// Only the final token of a qualified name denotes the object. A namespace
/// component may itself have the name of an unrelated AL object.
pub(super) enum TypeReference<'a> {
    Namespace,
    Object {
        keyword: &'a str,
        namespace: Option<&'a str>,
    },
}

impl TypeReference<'_> {
    pub(super) fn resolve(
        &self,
        workspace: &Workspace,
        uri: &Url,
        name: &str,
    ) -> Option<resolution::ObjectTarget> {
        match self {
            Self::Namespace => None,
            Self::Object { keyword, namespace } => resolution::workspace_objects::declared_object(
                workspace, uri, name, keyword, *namespace,
            ),
        }
    }

    pub(super) fn binding_qualifier(&self) -> String {
        match self {
            Self::Namespace => "namespace".to_owned(),
            Self::Object { keyword, namespace } => format!(
                "{} {}",
                keyword.to_ascii_lowercase(),
                namespace.unwrap_or_default().identifier_key()
            ),
        }
    }
}

pub(super) fn type_reference_at<'a>(
    node: tree_sitter::Node<'_>,
    source: &'a [u8],
) -> Option<TypeReference<'a>> {
    let mut name = al_syntax::binding::outermost_name(node);
    let mut parent = name.parent()?;
    if parent.kind() == "qualified_name" {
        name = parent;
        parent = parent.parent()?;
    }
    let keyword = match parent.kind() {
        "namespace_or_using_declaration" => return Some(TypeReference::Namespace),
        // The grammar parses SourceTable as a property, but its value
        // denotes a Record subtype even when a page shares the name.
        "property_assignment"
            if parent.child_by_field_name("value")? == name
                && parent
                    .child_by_field_name("name")?
                    .utf8_text(source)
                    .ok()?
                    .eq_ignore_ascii_case("SourceTable") =>
        {
            "Record"
        }
        "type_reference" => {
            let leading = parent.child(0)?;
            let keyword = leading.utf8_text(source).ok()?;
            if name.start_byte() < leading.end_byte() || !is_object_type(keyword) {
                return None;
            }
            keyword
        }
        _ => return None,
    };
    let namespace = if name.kind() == "qualified_name" {
        if node.end_byte() != name.end_byte() {
            return Some(TypeReference::Namespace);
        }
        let (prefix, _) = resolution::type_text::split_last(name.utf8_text(source).ok()?, ".")?;
        Some(prefix.trim())
    } else {
        None
    };
    Some(TypeReference::Object { keyword, namespace })
}

pub(super) fn find_same_file_procedure_decl<'tree>(
    tree: &'tree tree_sitter::Tree,
    source: &[u8],
    target: &str,
    at: tree_sitter::Node<'tree>,
    arguments: Option<usize>,
) -> Result<Option<tree_sitter::Range>, Ambiguous> {
    Ok(select_overload(
        procedure_names_in_scope(tree, source, target, at).into_iter(),
        ProcedureLookup::Call(arguments),
        false,
        |name| name.parent(),
    )?
    .map(|name| name.range()))
}

pub(super) fn procedure_names_in_scope<'tree>(
    tree: &'tree tree_sitter::Tree,
    source: &[u8],
    target: &str,
    at: tree_sitter::Node<'tree>,
) -> Vec<tree_sitter::Node<'tree>> {
    let mut named = Vec::new();
    visit_procedure_names(procedure_scope(tree, at), source, |value, name| {
        if value.is_identifier(target) {
            named.push(name);
        }
    });
    named
}

fn procedure_scope<'tree>(
    tree: &'tree tree_sitter::Tree,
    at: tree_sitter::Node<'tree>,
) -> tree_sitter::Node<'tree> {
    // A source file may declare several objects. Only the enclosing one
    // contributes overloads to a bare call.
    al_syntax::find_ancestor(at, |n| n.kind() == "object_declaration")
        .unwrap_or_else(|| tree.root_node())
}

fn visit_procedure_names<'tree>(
    root: tree_sitter::Node<'tree>,
    source: &[u8],
    mut visit: impl FnMut(&str, tree_sitter::Node<'tree>),
) {
    visit_procedure_headers(root, |_, name| {
        if let Some(value) = al_syntax::node_text_clean(name, source) {
            visit(&value, name);
        }
    });
}

/// Procedures and triggers can occur inside sections, controls and fields.
/// Their parameter lists and statement blocks cannot declare more procedures.
pub(super) fn visit_procedure_headers<'tree>(
    root: tree_sitter::Node<'tree>,
    mut visit: impl FnMut(tree_sitter::Node<'tree>, tree_sitter::Node<'tree>),
) {
    al_syntax::traversal::walk_with_ancestors(root, |node, _| {
        match node.kind() {
            "procedure_declaration" | "trigger_declaration" | "event_procedure_declaration" => {
                if let Some(name) = node.child_by_field_name("name") {
                    visit(node, name);
                }
            }
            "begin_end_block" | "parameter_list" if !node.has_error() => return false,
            _ => {}
        }
        true
    });
}

/// True when `node` is the target of an `extends`/`implements` clause, e.g. the
/// `Customer` in `tableextension … extends Customer`. That target is an object
/// reference, so it must resolve to the object — not to a same-file identifier
/// match such as the `Customer` segment of a `using …;` line.
fn is_object_modifier_target(node: tree_sitter::Node) -> bool {
    let mut cur = node.parent();
    while let Some(n) = cur {
        match n.kind() {
            "object_modifier" | "implements_clause" => return true,
            // Reached the object body — we're past the header, so not a target.
            "object_body" => return false,
            _ => {}
        }
        cur = n.parent();
    }
    false
}

fn find_package_entry_for_type(
    workspace: &Workspace,
    uri: &Url,
    type_name: &str,
    subtype: Option<&str>,
) -> Option<std::sync::Arc<SymbolEntry>> {
    let entries = if let Some(name) = subtype {
        crate::resolution::members::package_objects(workspace, name, type_name, Some(uri))
    } else {
        // An explicit object reference can also arrive as just its name.
        if al_syntax::language_data::object_type_by_keyword(type_name).is_some() {
            return None;
        }
        workspace.symbols.get_by_name(type_name)
    };
    entries.into_iter().find(|e| !e.kind.is_extension())
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_symbols::{ObjectKind, SymbolEntry};
    use al_workspace::Workspace;

    fn definition(workspace: &Workspace, uri: &Url, position: Position) -> Option<Vec<Location>> {
        super::definition(workspace, uri, position).unwrap()
    }

    fn test_uri() -> Url {
        Url::parse("file:///test/src/Test.al").unwrap()
    }

    fn open_doc(ws: &Workspace, uri: &Url, al_code: &str) {
        ws.documents.open(uri.clone(), al_code.to_string()).unwrap();
    }

    fn make_entry(kind: ObjectKind, id: i32, name: &str) -> SymbolEntry {
        SymbolEntry {
            kind,
            id,
            name: name.to_string(),
            package: "TestPkg".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn unknown_identifier_returns_none() {
        let ws = Workspace::new();
        let uri = test_uri();
        open_doc(
            &ws,
            &uri,
            r#"codeunit 50100 "Test"
{
    procedure Foo()
    begin
        UnknownThing := 1;
    end;
}"#,
        );
        let pos = Position {
            line: 4,
            character: 8,
        };
        let result = definition(&ws, &uri, pos);
        assert!(result.is_none(), "unknown identifier should return None");
    }

    #[test]
    fn local_variable_resolved_by_type_resolver() {
        let ws = Workspace::new();
        let uri = test_uri();
        open_doc(
            &ws,
            &uri,
            r#"codeunit 50100 "Test"
{
    procedure Foo()
    var
        MyVar: Integer;
    begin
        MyVar := 42;
    end;
}"#,
        );
        let pos = Position {
            line: 6,
            character: 8,
        };
        let result = definition(&ws, &uri, pos);
        assert!(result.is_some(), "should resolve local variable");
        let locs = result.unwrap();
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].uri, uri);
        assert!(
            locs[0].range.start.line <= 4,
            "should point to declaration, got line {}",
            locs[0].range.start.line
        );
    }

    #[test]
    fn definition_returns_none_for_empty_workspace() {
        let ws = Workspace::new();
        let uri = test_uri();
        let pos = Position {
            line: 0,
            character: 0,
        };
        let result = definition(&ws, &uri, pos);
        assert!(result.is_none(), "empty workspace should return None");
    }

    #[test]
    fn symbol_index_hit_for_known_object() {
        let ws = Workspace::new();
        let uri = test_uri();

        ws.symbols
            .add_entries(&[make_entry(ObjectKind::Table, 18, "Customer")]);

        open_doc(
            &ws,
            &uri,
            r#"codeunit 50100 "Test"
{
    procedure Foo()
    var
        Cust: Record "Customer";
    begin
    end;
}"#,
        );
        let pos = Position {
            line: 4,
            character: 24,
        };
        let result = definition(&ws, &uri, pos);
        assert!(result.is_some(), "known package object should return Some");
    }

    #[test]
    fn file_index_hit_for_workspace_object() {
        let ws = Workspace::new();
        let uri = test_uri();

        let table_path = std::path::PathBuf::from("/test/src/MyTable.al");
        ws.file_index.add_file(
            table_path.clone(),
            r#"table 50100 "My Table"
{
    fields
    {
        field(1; "No."; Code[20]) { }
    }
}"#
            .to_string(),
        );

        open_doc(
            &ws,
            &uri,
            r#"codeunit 50100 "Test"
{
    procedure Foo()
    var
        Rec: Record "My Table";
    begin
    end;
}"#,
        );
        let pos = Position {
            line: 4,
            character: 24,
        };
        let result = definition(&ws, &uri, pos);
        assert!(
            result.is_some(),
            "workspace object should be found via file index"
        );
        let locs = result.unwrap();
        assert_eq!(locs[0].uri, Url::from_file_path(&table_path).unwrap());
    }

    /// The table is the second object of its file. The typed scan read only
    /// each file's first object and missed it, and the name-only fallback
    /// then answered with the first object's range, the codeunit's.
    #[test]
    fn a_record_type_resolves_to_a_table_declared_second_in_its_file() {
        let ws = Workspace::new();
        let uri = test_uri();
        let table_path = std::path::PathBuf::from("/test/src/MyTable.al");
        ws.file_index.add_file(
            table_path.clone(),
            "codeunit 50110 \"My Table Mgt\"\n{\n}\n\ntable 50100 \"My Table\"\n{\n    fields\n    {\n        field(1; \"No.\"; Code[20]) { }\n    }\n}\n"
                .to_string(),
        );
        open_doc(
            &ws,
            &uri,
            r#"codeunit 50101 "Test"
{
    procedure Foo()
    var
        Rec: Record "My Table";
    begin
    end;
}"#,
        );
        let locs = definition(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 24,
            },
        )
        .expect("the workspace table resolves");
        assert_eq!(locs[0].uri, Url::from_file_path(&table_path).unwrap());
        assert_eq!(locs[0].range.start.line, 4, "the table's declaration");
    }

    /// A quoted object name with no type keyword goes through the name-only
    /// resolver, which answered with the file's first object.
    #[test]
    fn a_quoted_object_name_resolves_to_its_own_declaration_in_a_multi_object_file() {
        let ws = Workspace::new();
        let uri = test_uri();
        let path = std::path::PathBuf::from("/test/src/Posting.al");
        ws.file_index.add_file(
            path.clone(),
            "table 50200 \"Posting Buffer\"\n{\n}\n\ncodeunit 50110 \"Posting Mgt\"\n{\n}\n"
                .to_string(),
        );
        open_doc(
            &ws,
            &uri,
            "codeunit 50101 \"Test\"\n{\n    procedure Foo()\n    begin\n        Codeunit.Run(Codeunit::\"Posting Mgt\");\n    end;\n}\n",
        );
        // Line 4: `        Codeunit.Run(Codeunit::"Posting Mgt");`, the name at 31.
        let locs = definition(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 33,
            },
        )
        .expect("the workspace codeunit resolves");
        assert_eq!(locs[0].uri, Url::from_file_path(&path).unwrap());
        assert_eq!(locs[0].range.start.line, 4, "the codeunit's declaration");
    }

    /// A bare object name reaches the file-index owner lookup, which placed
    /// the location on the file's first object.
    #[test]
    fn a_bare_object_name_resolves_to_its_own_declaration_in_a_multi_object_file() {
        let ws = Workspace::new();
        let uri = test_uri();
        let path = std::path::PathBuf::from("/test/src/Posting.al");
        ws.file_index.add_file(
            path.clone(),
            "table 50200 PostingBuffer\n{\n}\n\ncodeunit 50110 PostingMgt\n{\n}\n".to_string(),
        );
        open_doc(
            &ws,
            &uri,
            "codeunit 50101 \"Test\"\n{\n    procedure Foo()\n    begin\n        Codeunit.Run(Codeunit::PostingMgt);\n    end;\n}\n",
        );
        // Line 4: `        Codeunit.Run(Codeunit::PostingMgt);`, the name at 31.
        let locs = definition(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 33,
            },
        )
        .expect("the workspace codeunit resolves");
        assert_eq!(locs[0].uri, Url::from_file_path(&path).unwrap());
        assert_eq!(locs[0].range.start.line, 4, "the codeunit's declaration");
    }

    #[test]
    fn unquoted_record_type_resolves_to_table_not_page_or_self() {
        // `c: Record Customer` — the subtype is an unquoted single word, and a
        // same-named page is indexed last. Go-to-definition must resolve to the
        // table regardless of where in the token the cursor sits, and must
        // never return the cursor's own usage.
        let ws = Workspace::new();
        let table_path = std::path::PathBuf::from("/ws/Customer.Table.al");
        let page_path = std::path::PathBuf::from("/ws/Customer.Page.al");
        ws.file_index.add_file(
            table_path.clone(),
            "table 50100 Customer\n{\n    fields\n    {\n        field(1; \"No.\"; Code[20]) { }\n    }\n}\n".to_string(),
        );
        // Page added AFTER the table, so the name-only index would return the page.
        ws.file_index.add_file(
            page_path.clone(),
            "page 50100 Customer\n{\n    layout { }\n}\n".to_string(),
        );

        let uri = Url::parse("file:///ws/Consumer.al").unwrap();
        open_doc(
            &ws,
            &uri,
            "codeunit 50101 Consumer\n{\n    procedure Foo()\n    var\n        c: Record Customer;\n    begin\n        c.Init();\n    end;\n}\n",
        );

        let table_uri = Url::from_file_path(&table_path).unwrap();
        // Line 4: "        c: Record Customer;" → `Customer` at columns 18..26.
        for col in [18u32, 22u32] {
            let pos = Position {
                line: 4,
                character: col,
            };
            let locs = definition(&ws, &uri, pos)
                .unwrap_or_else(|| panic!("expected a definition at column {col}"));
            assert_eq!(locs.len(), 1, "one location at column {col}");
            assert_eq!(
                locs[0].uri, table_uri,
                "column {col} must resolve to the TABLE, not the page or the cursor's own usage"
            );
        }
    }

    #[test]
    fn subscriber_selects_the_visible_owner_before_checking_its_event() {
        let ws = Workspace::new();
        let publisher = "namespace Actual;\ncodeunit 50100 P\n{\n    [IntegrationEvent(false, false)]\n    procedure OnDone() begin end;\n}";
        ws.file_index
            .add_file("/ws/A.al".into(), publisher.to_string());
        ws.file_index.add_file(
            "/ws/B.al".into(),
            publisher
                .replace("Actual", "Other")
                .replace("50100", "50101"),
        );
        let uri = Url::parse("file:///ws/Listener.al").unwrap();
        let lookup = |scope: &str| {
            let attr = "    [EventSubscriber(ObjectType::Codeunit, Codeunit::P, 'OnDone', '', false, false)]";
            open_doc(&ws, &uri, &format!("{scope}\ncodeunit 50102 Listener\n{{\n{attr}\n    local procedure Handle() begin end;\n}}"));
            definition(
                &ws,
                &uri,
                Position {
                    line: 3,
                    character: attr.find("OnDone").unwrap() as u32,
                },
            )
            .map(|locations| {
                assert_eq!(locations.len(), 1);
                let range = locations[0].range;
                assert_eq!(
                    (range.start.line, range.start.character, range.end.character),
                    (4, 14, 20)
                );
                locations[0].uri.to_string()
            })
        };
        assert_eq!(
            lookup("namespace Actual;").as_deref(),
            Some("file:///ws/A.al")
        );
        assert_eq!(
            lookup("namespace Client; using Other;").as_deref(),
            Some("file:///ws/B.al")
        );
        assert_eq!(
            lookup("namespace Actual; using Other;").as_deref(),
            Some("file:///ws/A.al")
        );
        assert!(lookup("namespace Client; using Other; using Actual;").is_none());
        ws.file_index.add_file(
            "/ws/A.al".into(),
            publisher.replace("[IntegrationEvent(false, false)]", ""),
        );
        assert!(lookup("namespace Actual; using Other;").is_none());
    }

    #[test]
    fn subscriber_navigation_preserves_the_selected_object_and_rename_binding() {
        let ws = Workspace::new();
        let publisher = "namespace Actual;\ntable 50100 P\n{\n    [IntegrationEvent(false, false)]\n    procedure OnDone() begin end;\n}\ncodeunit 50101 P\n{\n    [IntegrationEvent(false, false)]\n    procedure OnDone() begin end;\n    procedure RaiseIt() begin end;\n}";
        ws.file_index
            .add_file("/ws/Events.al".into(), publisher.to_string());
        let uri = Url::parse("file:///ws/Listener.al").unwrap();
        let lookup = |kind: &str, selector: &str| {
            let attr = format!(
                "    [EventSubscriber(ObjectType::{kind}, {selector}, 'onDONE', '', false, false)]"
            );
            open_doc(&ws, &uri, &format!("codeunit 50102 Listener\n{{\n{attr}\n    local procedure Handle() begin end;\n}}"));
            let at = Position {
                line: 2,
                character: attr.find("onDONE").unwrap() as u32,
            };
            assert!(crate::queries::rename::rename(&ws, &uri, at, "RaiseIt")
                .unwrap()
                .is_none());
            definition(&ws, &uri, at).map(|locations| {
                assert_eq!(locations.len(), 1);
                assert_eq!(locations[0].uri.as_str(), "file:///ws/Events.al");
                let range = locations[0].range;
                assert_eq!((range.start.character, range.end.character), (14, 20));
                range.start.line
            })
        };
        assert_eq!(lookup("Codeunit", "Codeunit::P"), Some(9));
        assert_eq!(lookup("Table", "Database::P"), Some(4));
        assert_eq!(lookup("Codeunit", "Page::P"), None);
        assert_eq!(lookup("Codeunit", "Codeunit::Missing.P"), None);
        ws.file_index.add_file(
            "/ws/Other.al".into(),
            publisher
                .replace("Actual", "Other")
                .replace("50100", "50110")
                .replace("50101", "50111"),
        );
        assert_eq!(lookup("Codeunit", "Codeunit::P"), None);
        assert_eq!(lookup("Codeunit", "coDEunit::aCTual.P"), Some(9));
        assert_eq!(lookup("Codeunit", "50101"), Some(9));
    }

    #[test]
    fn subscriber_literal_requires_one_published_event_on_the_selected_object() {
        let ws = Workspace::new();
        let publisher = "codeunit 50100 First\n{\n    [IntegrationEvent(false, false)]\n    local procedure OnDone() begin end;\n}";
        ws.file_index
            .add_file("/ws/First.al".into(), publisher.to_string());
        let second = publisher.replace("50100 First", "50101 Second");
        ws.file_index
            .add_file("/ws/Second.al".into(), second.clone());
        let lookup = |selector: &str, line: u32| {
            let uri = Url::parse("file:///ws/Listener.al").unwrap();
            let text = format!(
                "codeunit 50102 Listener\n{{\n    [EventSubscriber(ObjectType::Codeunit, {selector}, 'OnDone', '', false, false)]\n    local procedure Handle()\n    begin\n        Message('OnDone');\n    end;\n}}"
            );
            open_doc(&ws, &uri, &text);
            let character = text
                .lines()
                .nth(line as usize)
                .unwrap()
                .find("OnDone")
                .unwrap() as u32;
            definition(&ws, &uri, Position { line, character })
        };
        for selector in ["Codeunit::Second", "50101"] {
            let locations = lookup(selector, 2).unwrap();
            assert_eq!(locations.len(), 1);
            assert_eq!(locations[0].uri.as_str(), "file:///ws/Second.al");
            let range = locations[0].range;
            assert_eq!((range.start.line, range.start.character), (3, 20));
            assert_eq!((range.end.line, range.end.character), (3, 26));
        }
        assert!(lookup("Codeunit::Second", 5).is_none());
        assert!(lookup("Codeunit::Missing", 2).is_none());
        ws.file_index.add_file(
            "/ws/Second.al".into(),
            second.replace("[IntegrationEvent(false, false)]", ""),
        );
        assert!(lookup("Codeunit::Second", 2).is_none());
        ws.file_index
            .add_file("/ws/Second.al".into(), second.clone());
        ws.file_index
            .add_file("/ws/Duplicate.al".into(), second.replace("50101", "50103"));
        assert!(lookup("Codeunit::Second", 2).is_none());
    }

    #[test]
    fn source_table_uses_the_table_namespace_and_never_falls_back_by_name() {
        for (value, expected) in [
            (r#"Sample.Right."Stock Item""#, Some("Right")),
            (r#"Sample.Left."Stock Item""#, Some("Left")),
            (r#""Stock Item""#, Some("Right")),
            (r#"Sample.Missing."Stock Item""#, None),
        ] {
            let ws = Workspace::new();
            for (id, namespace) in [(50100, "Left"), (50101, "Right")] {
                ws.file_index.add_file(
                    format!("/ws/{namespace}.al").into(),
                    format!("namespace Sample.{namespace};\ntable {id} \"Stock Item\"\n{{\n}}\n"),
                );
            }
            ws.file_index.add_file(
                "/ws/Card.al".into(),
                "namespace Sample.Right;\npage 50102 \"Stock Item\" { }".to_string(),
            );
            let uri = Url::parse("file:///ws/Consumer.al").unwrap();
            let property = format!("    SourceTable = {value};");
            open_doc(
                &ws,
                &uri,
                &format!("namespace Sample.Right;\npage 50103 Consumer\n{{\n{property}\n}}"),
            );
            let position = Position {
                line: 3,
                character: property.find("Stock").unwrap() as u32,
            };
            let locations = definition(&ws, &uri, position);
            if let Some(namespace) = expected {
                let locations = locations.unwrap();
                assert_eq!(locations.len(), 1);
                assert_eq!(
                    locations[0].uri.as_str(),
                    format!("file:///ws/{namespace}.al")
                );
                assert_eq!(
                    locations[0].range.start,
                    Position {
                        line: 1,
                        character: 0
                    }
                );
                assert_eq!(
                    locations[0].range.end,
                    Position {
                        line: 3,
                        character: 1
                    }
                );
            } else {
                assert!(locations.is_none(), "{value}: {locations:?}");
            }
        }
    }

    /// A field a workspace table extension adds to a package table: the
    /// composed package members carry no location, so this landed on the
    /// package outline of the base table.
    #[test]
    fn a_field_from_a_workspace_table_extension_resolves_to_the_extension() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Table,
            id: 18,
            name: "Customer".to_string(),
            package: "Base Application".to_string(),
            fields: vec![al_symbols::FieldSymbol {
                id: 1,
                name: "No.".to_string(),
                type_name: "Code[20]".to_string(),
                properties: Vec::new(),
            }],
            ..Default::default()
        }]);
        let extension = std::path::PathBuf::from("/ws/CustExt.TableExt.al");
        ws.file_index.add_file(
            extension.clone(),
            r#"tableextension 50100 "Cust Ext" extends Customer
{
    fields
    {
        field(50100; "Loyalty Tier"; Code[10]) { }
    }
}
"#
            .to_string(),
        );
        let uri = Url::parse("file:///ws/Loyalty.Codeunit.al").unwrap();
        open_doc(
            &ws,
            &uri,
            r#"codeunit 50101 Loyalty
{
    procedure SetTier(var Cust: Record Customer)
    begin
        Cust."Loyalty Tier" := 'GOLD';
    end;
}
"#,
        );

        // Line 4 is `        Cust."Loyalty Tier" := 'GOLD';`.
        let locs = definition(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 16,
            },
        )
        .expect("the extension field must resolve");
        assert_eq!(
            locs[0].uri,
            Url::from_file_path(&extension).unwrap(),
            "{locs:?}"
        );
        assert_eq!(locs[0].range.start.line, 4, "{locs:?}");
    }

    /// A record's member that the table does not have is not any same-named
    /// procedure elsewhere: `Cust.Refresh()` used to land on a page
    /// extension's `Refresh`.
    #[test]
    fn an_unknown_member_of_a_resolved_record_does_not_jump_by_name() {
        let ws = Workspace::new();
        let page_extension = std::path::PathBuf::from("/ws/CustCard.PageExt.al");
        ws.file_index.add_file(
            page_extension.clone(),
            r#"pageextension 50102 "Cust Card Ext" extends Customer
{
    procedure Refresh()
    begin
    end;
}
"#
            .to_string(),
        );
        let uri = Url::parse("file:///ws/Uses.Codeunit.al").unwrap();
        open_doc(
            &ws,
            &uri,
            r#"codeunit 50101 Uses
{
    procedure Run(var Cust: Record Customer)
    begin
        Cust.Refresh();
    end;
}
"#,
        );

        // Line 4 is `        Cust.Refresh();`.
        let locs = definition(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 14,
            },
        )
        .unwrap_or_default();
        let page_uri = Url::from_file_path(&page_extension).unwrap();
        assert!(
            locs.iter().all(|location| location.uri != page_uri),
            "{locs:?}"
        );
    }

    /// A bare field name inside the table's own procedure is an implicit `Rec`
    /// access, so it resolves to the field declaration. A local of the same
    /// name shadows the field, and the subtype of a `Record` type reference is
    /// still an object.
    #[test]
    fn a_bare_field_name_in_a_tables_own_procedure_resolves_to_the_field() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///ws/Shipment.Table.al").unwrap();
        open_doc(
            &ws,
            &uri,
            r#"table 50100 "Shipment"
{
    procedure Stamp()
    var
        Amount: Decimal;
    begin
        "Posting Date" := Today();
        Amount := 0;
    end;

    fields
    {
        field(1; "Posting Date"; Date) { }
        field(2; Amount; Decimal) { }
    }
}
"#,
        );

        // Line 6 is `        "Posting Date" := Today();`.
        let locs = definition(
            &ws,
            &uri,
            Position {
                line: 6,
                character: 14,
            },
        )
        .expect("a bare field use must resolve");
        assert_eq!(locs[0].uri, uri);
        assert_eq!(
            locs[0].range.start.line, 12,
            "must land on the field declaration, not on another use: {locs:?}"
        );

        // Line 7 is `        Amount := 0;`, and `Amount` is a local here.
        let locs = definition(
            &ws,
            &uri,
            Position {
                line: 7,
                character: 10,
            },
        )
        .expect("the local must resolve");
        assert_eq!(
            locs[0].range.start.line, 4,
            "a local shadows the field of the same name: {locs:?}"
        );
    }

    #[test]
    fn procedure_reverse_index_hit() {
        let ws = Workspace::new();
        let uri = test_uri();

        let cu_path = std::path::PathBuf::from("/test/src/Helper.al");
        ws.file_index.add_file(
            cu_path.clone(),
            r#"codeunit 50101 "Helper"
{
    procedure DoSomething()
    begin
    end;
}"#
            .to_string(),
        );

        open_doc(
            &ws,
            &uri,
            r#"codeunit 50100 "Test"
{
    procedure Foo()
    begin
        DoSomething();
    end;
}"#,
        );
        let pos = Position {
            line: 4,
            character: 8,
        };
        let result = definition(&ws, &uri, pos);
        assert!(
            result.is_some(),
            "cross-file procedure should be found via reverse index"
        );
        let locs = result.unwrap();
        assert_eq!(locs[0].uri, Url::from_file_path(&cu_path).unwrap());
    }

    #[test]
    fn find_package_entry_skips_extensions() {
        let ws = Workspace::new();
        let mut ext = make_entry(ObjectKind::TableExtension, 50100, "Customer");
        ext.extends = Some("Customer".to_string());
        let base = make_entry(ObjectKind::Table, 18, "Customer");
        ws.symbols.add_entries(&[ext, base]);

        let result = find_package_entry_for_type(&ws, &test_uri(), "Record", Some("Customer"));
        assert!(result.is_some());
        assert_eq!(
            result.unwrap().kind,
            ObjectKind::Table,
            "should prefer base object over extension"
        );
    }

    #[test]
    fn qualified_package_member_definitions_use_the_receiver_kind_and_namespace() {
        let ws = Workspace::new();
        let mut page = make_entry(ObjectKind::Page, 18, "Customer");
        page.namespace = "Sales.Customers".into();
        let mut table = make_entry(ObjectKind::Table, 18, "Customer");
        table.namespace = "Sales.Customers".into();
        let mut mock = make_entry(ObjectKind::Table, 50118, "Customer");
        mock.namespace = "Tests".into();
        ws.symbols.add_entries(&[page, table, mock]);

        for (name, expected) in [("Sales.customers.Customer", 18), ("Tests.Customer", 50118)] {
            let entry =
                find_package_entry_for_type(&ws, &test_uri(), "Record", Some(name)).unwrap();
            assert_eq!((entry.kind, entry.id), (ObjectKind::Table, expected));
        }
        assert!(
            find_package_entry_for_type(&ws, &test_uri(), "Page", Some("Tests.Customer")).is_none()
        );
        assert!(
            find_package_entry_for_type(&ws, &test_uri(), "Record", Some("Customer"))
                .is_some_and(|entry| entry.kind == ObjectKind::Table)
        );
    }

    #[test]
    fn find_package_entry_returns_none_for_unknown() {
        let ws = Workspace::new();
        let result = find_package_entry_for_type(&ws, &test_uri(), "Record", Some("Nonexistent"));
        assert!(result.is_none());
    }

    use crate::queries::Position;

    fn open(ws: &Workspace, src: &str) -> Url {
        let uri = Url::parse("file:///tmp/def-test.al").unwrap();
        ws.documents.open(uri.clone(), src.to_string()).unwrap();
        uri
    }

    #[test]
    fn definition_jumps_to_forward_declared_procedure() {
        let src = "codeunit 50100 \"Test\"\n{\n    procedure Caller()\n    begin\n        Add(1, 2);\n    end;\n\n    procedure Add(A: Integer; B: Integer): Integer\n    begin\n        exit(A + B);\n    end;\n}\n";
        let ws = Workspace::new();
        let uri = open(&ws, src);
        let result = definition(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 8,
            },
        )
        .expect("definition should resolve");
        let loc = result.first().expect("at least one location");
        assert_eq!(
            loc.range.start.line, 7,
            "expected declaration on line 7, got {:?}",
            loc.range
        );
    }

    #[test]
    fn definition_does_not_return_callsite_for_known_procedure() {
        let src = "codeunit 50100 \"Test\"\n{\n    procedure Caller()\n    begin\n        Helper();\n    end;\n\n    procedure Helper()\n    begin\n    end;\n}\n";
        let ws = Workspace::new();
        let uri = open(&ws, src);
        let result = definition(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 8,
            },
        )
        .expect("definition should resolve");
        let loc = &result[0];
        assert_ne!(loc.range.start.line, 4);
        assert_eq!(loc.range.start.line, 7);
    }

    #[test]
    fn find_package_entry_uses_type_name_when_not_record() {
        let ws = Workspace::new();
        ws.symbols
            .add_entries(&[make_entry(ObjectKind::Codeunit, 50100, "MyHelper")]);

        let result = find_package_entry_for_type(&ws, &test_uri(), "MyHelper", None);
        assert!(result.is_some());
        assert_eq!(result.unwrap().name, "MyHelper");
    }
}
