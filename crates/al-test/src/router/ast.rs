//! Classifying one procedure: its declarations, the types it references and
//! the calls it makes.

use super::*;
use al_syntax::IdentifierText;

#[allow(clippy::too_many_arguments)]
pub(super) fn classify_procedure_ast(
    workspace: &Workspace,
    catalog: &ProcedureCatalog,
    location: &ProcedureLocation,
    decision: &mut RoutingDecision,
    reasons: &mut Vec<RoutingReason>,
    reachable: bool,
    handler_support: LocalHandlerSupport,
    tables: &mut Vec<String>,
) {
    let Some((text, tree)) = workspace.file_index.get_cached_parse(&location.file) else {
        *decision = RoutingDecision::LiveBc;
        push_reason(
            reasons,
            RoutingReason {
                message: format!(
                    "no cached parse for reachable procedure '{}'; routing conservatively",
                    location.name
                ),
                file: Some(location.file.to_string_lossy().into_owned()),
                line: None,
            },
        );
        return;
    };
    let bytes = text.as_bytes();
    let scope = object_scope(workspace, &location.file, &tree, &location.object);
    let Some(procedure) = find_callable_node(scope, bytes, &location.name) else {
        *decision = RoutingDecision::LiveBc;
        push_reason(
            reasons,
            RoutingReason {
                message: format!(
                    "cannot locate syntax node for reachable procedure '{}'; routing conservatively",
                    location.name
                ),
                file: Some(location.file.to_string_lossy().into_owned()),
                line: None,
            },
        );
        return;
    };
    classify_declaration(
        workspace,
        catalog,
        location,
        (&tree, &text, procedure),
        (decision, reasons),
        reachable,
        handler_support,
        tables,
    );
}

/// Classify one procedure or trigger body. Workspace tables with code that
/// the body uses are added to `tables`, for their code to be classified too.
#[allow(clippy::too_many_arguments)]
pub(super) fn classify_declaration(
    workspace: &Workspace,
    catalog: &ProcedureCatalog,
    location: &ProcedureLocation,
    (tree, text, procedure): (&tree_sitter::Tree, &str, tree_sitter::Node<'_>),
    (decision, reasons): (&mut RoutingDecision, &mut Vec<RoutingReason>),
    reachable: bool,
    handler_support: LocalHandlerSupport,
    tables: &mut Vec<String>,
) {
    let bytes = text.as_bytes();
    let resolver = al_syntax::TypeResolver::new(tree, text);
    let mut stack = vec![procedure];
    while let Some(node) = stack.pop() {
        if node != procedure
            && matches!(
                node.kind(),
                "procedure_declaration" | "trigger_declaration" | "event_declaration"
            )
        {
            continue;
        }
        if node.kind() == "regular_variable_declaration" || node.kind() == "parameter" {
            if let Some(type_node) = node.child_by_field_name("type") {
                classify_type_reference(
                    workspace,
                    type_node,
                    bytes,
                    &location.file,
                    (decision, reasons),
                    reachable,
                    tables,
                );
            }
        } else if node.kind() == "postfix_expression" {
            classify_call(
                workspace,
                &resolver,
                node,
                bytes,
                &location.file,
                (decision, reasons),
                CallRoutingContext {
                    reachable,
                    handler_support,
                    catalog,
                    object: &location.object,
                },
            );
        } else if node.kind() == "attribute" {
            let attr = node.utf8_text(bytes).unwrap_or("");
            let attr_lower = attr.to_ascii_lowercase();
            if attr_lower.contains("testpermissions") {
                promote(
                    decision,
                    reasons,
                    RoutingDecision::LiveBc,
                    "uses TestPermissions (requires BC authorization semantics)",
                    &location.file,
                    node,
                    reachable,
                );
            } else if attr_lower.contains("handler")
                && !attr_lower.contains("handlerfunctions")
                && !attr_lower.contains("messagehandler")
                && !attr_lower.contains("confirmhandler")
                && !attr_lower.contains("strmenuhandler")
                && !attr_lower.contains("hyperlinkhandler")
            {
                promote(
                    decision,
                    reasons,
                    RoutingDecision::LiveBc,
                    &format!("uses unsupported test handler attribute {attr}"),
                    &location.file,
                    node,
                    reachable,
                );
            }
            // An attribute's arguments are not executed: `ObjectType::Table`
            // and `Database::Customer` in an `[EventSubscriber]` were read as
            // enum uses that need live BC.
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
}

pub(super) fn classify_type_reference(
    workspace: &Workspace,
    type_node: tree_sitter::Node<'_>,
    source: &[u8],
    file: &std::path::Path,
    (decision, reasons): (&mut RoutingDecision, &mut Vec<RoutingReason>),
    reachable: bool,
    tables: &mut Vec<String>,
) {
    let raw = type_node.utf8_text(source).unwrap_or("").trim();
    let (kind, subtype) = split_type_reference(raw);
    let kind_lower = kind.to_ascii_lowercase();

    if PLATFORM_TYPES
        .iter()
        .any(|platform| kind_lower.eq_ignore_ascii_case(platform))
    {
        promote(
            decision,
            reasons,
            RoutingDecision::LiveBc,
            &format!("uses platform type '{kind}'"),
            file,
            type_node,
            reachable,
        );
        return;
    }

    if kind_lower == "record" {
        let Some(table) = subtype.filter(|name| !name.is_empty()) else {
            promote(
                decision,
                reasons,
                RoutingDecision::LiveBc,
                "uses an untyped Record without a locally verifiable schema",
                file,
                type_node,
                reachable,
            );
            return;
        };
        let local_path = workspace.file_index.object_path_of_kind(&table, &["table"]);
        let (floor, message) = if let Some(path) = local_path {
            if table_has_code(workspace, &path, &table) {
                tables.push(table.clone());
            }
            if let Some(capability) = table_platform_capability(workspace, &path, &table) {
                (
                    RoutingDecision::LiveBc,
                    format!("record table '{table}' {capability}"),
                )
            } else {
                (
                    RoutingDecision::InterpRecord,
                    format!("uses workspace record table '{table}'"),
                )
            }
        } else {
            (
                RoutingDecision::LiveBc,
                format!("uses record table '{table}' without a workspace table definition"),
            )
        };
        promote(
            decision, reasons, floor, &message, file, type_node, reachable,
        );
    } else if kind_lower == "enum" {
        let local = subtype.as_deref().is_some_and(|name| {
            workspace
                .file_index
                .object_path_of_kind(name, &["enum"])
                .is_some()
        });
        if !local {
            promote(
                decision,
                reasons,
                RoutingDecision::LiveBc,
                &format!(
                    "uses enum '{}' without a workspace declaration for ordinal resolution",
                    subtype.unwrap_or_default()
                ),
                file,
                type_node,
                reachable,
            );
        }
    } else if matches!(kind_lower.as_str(), "page" | "report" | "xmlport" | "query") {
        promote(
            decision,
            reasons,
            RoutingDecision::LiveBc,
            &format!("uses platform object type '{kind}'"),
            file,
            type_node,
            reachable,
        );
    }
}

/// The JSON type a lowercased type keyword names.
pub(super) fn json_kind(type_name: &str) -> Option<al_runtime::interpreter::json::JsonKind> {
    use al_runtime::interpreter::json::JsonKind;
    match type_name {
        "jsonobject" => Some(JsonKind::Object),
        "jsonarray" => Some(JsonKind::Array),
        "jsontoken" => Some(JsonKind::Token),
        "jsonvalue" => Some(JsonKind::Value),
        _ => None,
    }
}

/// Why `Validate(Field, ...)` on table `table` must run on live BC: the
/// field's TableRelation cannot be checked locally (the runtime's own
/// [`al_runtime::interpreter::records::validate_relation`] decides).
fn validate_blocker(
    workspace: &Workspace,
    table: &str,
    call: tree_sitter::Node<'_>,
    source: &[u8],
) -> Option<String> {
    let arguments = call.child_by_field_name("call")?.utf8_text(source).ok()?;
    let inner = arguments.trim().strip_prefix('(')?.strip_suffix(')')?;
    let field = first_argument(inner).unquote_identifier().into_owned();
    al_runtime::interpreter::records::validate_relation(&*workspace.file_index, table, &field)
        .err()
        .map(|reason| format!("Validate: {reason}"))
}

/// Why a JSON `SelectToken` call must run on live BC: its path is a text
/// literal with a step the local runtime does not follow. A path built at
/// run time is left to the runtime, which refuses such a step by name.
pub(super) fn selecttoken_blocker(call: tree_sitter::Node<'_>, source: &[u8]) -> Option<String> {
    let arguments = call.child_by_field_name("call")?.utf8_text(source).ok()?;
    let inner = arguments.trim().strip_prefix('(')?.strip_suffix(')')?;
    let path = text_literal(first_argument(inner))?;
    al_runtime::interpreter::json::unsupported_path_step(&path)
        .map(|reason| format!("SelectToken: {reason}"))
}

/// The value of `text` when it is one AL text literal (`'a''b'` is `a'b`).
fn text_literal(text: &str) -> Option<String> {
    let mut chars = text.strip_prefix('\'')?.chars().peekable();
    let mut value = String::new();
    while let Some(c) = chars.next() {
        if c != '\'' {
            value.push(c);
        } else if chars.peek() == Some(&'\'') {
            chars.next();
            value.push('\'');
        } else {
            return chars.next().is_none().then_some(value);
        }
    }
    None
}

/// Why `Rename` on table `table` must run on live BC: a field relates to it
/// in a way the local rename does not follow (the runtime's own
/// [`al_runtime::interpreter::records::RelationIndex`] decides).
fn rename_blocker(
    workspace: &Workspace,
    catalog: &ProcedureCatalog,
    table: &str,
) -> Option<String> {
    workspace
        .file_index
        .object_path_of_kind(table, &["table"])?;
    catalog
        .relations
        .rename_cascades(&*workspace.file_index, table)
        .err()
        .map(|reason| format!("Rename: {reason}"))
}

/// How many arguments a member call passes, from its argument list.
fn argument_count(call: tree_sitter::Node<'_>) -> Option<usize> {
    let arguments = call.child_by_field_name("call")?;
    let mut cursor = arguments.walk();
    let count = arguments
        .named_children(&mut cursor)
        .find(|child| child.kind() == "expression_list")
        .map_or(0, |list| {
            let mut cursor = list.walk();
            list.named_children(&mut cursor)
                .filter(|child| child.kind() == "expression")
                .count()
        });
    Some(count)
}

/// The first comma-separated argument, outside quotes.
fn first_argument(arguments: &str) -> &str {
    let mut quote: Option<char> = None;
    for (at, c) in arguments.char_indices() {
        match (quote, c) {
            (Some(open), _) if c == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, ',') => return arguments[..at].trim(),
            _ => {}
        }
    }
    arguments.trim()
}

/// Whether table `table` declares triggers or procedures, which then run
/// locally and must be classified like any reachable code.
fn table_has_code(workspace: &Workspace, path: &std::path::Path, table: &str) -> bool {
    let Some((_, tree)) = workspace.file_index.get_cached_parse(path) else {
        return false;
    };
    let scope = object_scope(workspace, path, &tree, table);
    !table_code_declarations(scope).is_empty()
}

/// Every trigger (table and field) and procedure a table object declares.
pub(super) fn table_code_declarations(object: tree_sitter::Node<'_>) -> Vec<tree_sitter::Node<'_>> {
    let mut found = Vec::new();
    let mut stack = vec![object];
    while let Some(node) = stack.pop() {
        if matches!(node.kind(), "trigger_declaration" | "procedure_declaration") {
            found.push(node);
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    found
}

pub(super) fn table_platform_capability(
    workspace: &Workspace,
    path: &std::path::Path,
    table: &str,
) -> Option<String> {
    let (text, tree) = workspace.file_index.get_cached_parse(path)?;
    let bytes = text.as_bytes();
    let mut stack = vec![object_scope(workspace, path, &tree, table)];
    while let Some(node) = stack.pop() {
        if node.kind() == "property_assignment" {
            let property = node.utf8_text(bytes).unwrap_or("").to_ascii_lowercase();
            if property.contains("fieldclass") && property.contains("flowfilter") {
                return Some("declares FlowFilter fields that require BC execution".into());
            }
            if property.contains("calcformula") && property.contains("linked(") {
                return Some("uses a Linked CalcFormula that requires BC execution".into());
            }
            if property.trim_start().starts_with("permissions") {
                return Some("declares permission behavior that requires BC execution".into());
            }
            let name = node
                .child_by_field_name("name")
                .and_then(|n| n.utf8_text(bytes).ok())
                .unwrap_or("");
            if name.eq_ignore_ascii_case("AutoIncrement") {
                let value = property_value_text(node, bytes).unwrap_or_default();
                if !value.eq_ignore_ascii_case("false") {
                    let field = enclosing_field_name(node, bytes).unwrap_or_default();
                    return Some(format!(
                        "field '{field}' uses AutoIncrement, which the local runtime does not model"
                    ));
                }
            }
            if name.eq_ignore_ascii_case("InitValue") {
                let value = property_value_text(node, bytes).unwrap_or_default();
                if !is_literal_init_value(&value) {
                    let field = enclosing_field_name(node, bytes).unwrap_or_default();
                    return Some(format!(
                        "field '{field}' has an InitValue the local runtime cannot read"
                    ));
                }
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    None
}

/// The trimmed source text of a property value, from its first value node to
/// its last. A value can span several nodes.
fn property_value_text(node: tree_sitter::Node<'_>, bytes: &[u8]) -> Option<String> {
    let mut cursor = node.walk();
    let values: Vec<_> = node.children_by_field_name("value", &mut cursor).collect();
    let first = values.first()?;
    let last = values.last()?;
    let raw = std::str::from_utf8(bytes.get(first.start_byte()..last.end_byte())?).ok()?;
    Some(raw.trim().to_string())
}

/// The name of the field whose definition holds `node`: the second part of the
/// field's header.
fn enclosing_field_name(node: tree_sitter::Node<'_>, bytes: &[u8]) -> Option<String> {
    let mut section = node.parent();
    while let Some(current) = section {
        if current.kind() == "object_section" {
            break;
        }
        section = current.parent();
    }
    let section = section?;
    let mut cursor = section.walk();
    let header = section
        .named_children(&mut cursor)
        .find(|child| child.kind() == "parenthesized_block")?;
    let mut cursor = header.walk();
    let semicolons: Vec<_> = header
        .children(&mut cursor)
        .filter(|child| child.kind() == "semicolon")
        .collect();
    let start = semicolons.first()?.end_byte();
    let end = semicolons.get(1)?.start_byte();
    let raw = std::str::from_utf8(bytes.get(start..end)?).ok()?;
    Some(raw.trim().unquote_identifier().to_string())
}

/// True for the InitValue forms the local runtime reads: an integer, a
/// decimal, `true`, `false`, or text with no inner quote.
fn is_literal_init_value(value: &str) -> bool {
    let unsigned = value.strip_prefix('-').unwrap_or(value);
    let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if all_digits(unsigned) {
        return true;
    }
    if let Some((whole, fraction)) = unsigned.split_once('.') {
        if all_digits(whole) && all_digits(fraction) {
            return true;
        }
    }
    if value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("false") {
        return true;
    }
    value
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
        .is_some_and(|inner| !inner.contains('\''))
}

/// Where a method call on a record variable takes the test. A procedure the
/// table declares runs locally as table code, which is classified with the
/// table. A method the runtime implements runs locally. Any other needs live
/// BC.
fn record_method_route(
    workspace: &Workspace,
    catalog: &ProcedureCatalog,
    table: Option<&str>,
    receiver: &str,
    method: &str,
) -> (RoutingDecision, String) {
    let table_procedure = table.is_some_and(|table| {
        catalog.contains_key(&(table.identifier_key(), method.identifier_key()))
            && workspace
                .file_index
                .object_path_of_kind(table, &["table"])
                .is_some()
    });
    if table_procedure {
        (
            RoutingDecision::InterpRecord,
            format!("calls table procedure {receiver}.{method}"),
        )
    } else if al_runtime::interpreter::records::supports_record_method(method) {
        (
            RoutingDecision::InterpRecord,
            format!("calls supported Record.{method}"),
        )
    } else {
        (
            RoutingDecision::LiveBc,
            format!("calls unsupported Record.{method} (requires BC semantics)"),
        )
    }
}

/// A member written without parentheses (`R.Insert;`, `if R.FindFirst then`,
/// `R.LockTable;`, `Lib.Restore;`). On a record variable the runtime calls a
/// procedure of the table, then reads a field, then calls a record method, so
/// the router asks the same questions: a field adds no reason, and a call
/// takes the rule `R.Insert()` takes. On a codeunit or interface variable the
/// runtime always runs it as a call, so it takes the rule the call with
/// parentheses takes.
#[allow(clippy::too_many_arguments)]
fn classify_bare_member(
    workspace: &Workspace,
    resolver: &al_syntax::TypeResolver<'_>,
    catalog: &ProcedureCatalog,
    (primary, suffix): (tree_sitter::Node<'_>, tree_sitter::Node<'_>),
    receiver: &str,
    source: &[u8],
    file: &std::path::Path,
    (decision, reasons): (&mut RoutingDecision, &mut Vec<RoutingReason>),
    reachable: bool,
) {
    let Some(member_node) = suffix.child_by_field_name("member") else {
        return;
    };
    let member = member_node
        .utf8_text(source)
        .unwrap_or("")
        .unquote_identifier();
    let Some(decl) = resolver.resolve_type(receiver, syntax_position(primary, source)) else {
        return;
    };
    let type_name = decl.type_keyword().to_ascii_lowercase();
    if type_name == "codeunit" || type_name == "interface" {
        let blocker = if type_name == "codeunit" {
            codeunit_method_blocker(workspace, decl.type_subtype.as_deref(), &member)
        } else {
            Some(unverified_type_message(receiver, &member, &decl.type_name))
        };
        if let Some(message) = blocker {
            promote(
                decision,
                reasons,
                RoutingDecision::LiveBc,
                &message,
                file,
                member_node,
                reachable,
            );
        }
        return;
    }
    if type_name != "record" {
        return;
    }
    let Some(table) = decl.type_subtype.as_deref() else {
        return;
    };
    // A table outside the workspace already takes the test to live BC.
    if workspace
        .file_index
        .object_path_of_kind(table, &["table"])
        .is_none()
    {
        return;
    }
    if !catalog.contains_key(&(table.identifier_key(), member.identifier_key()))
        && al_runtime::interpreter::records::declares_field_in(
            &*workspace.file_index,
            table,
            &member,
        )
    {
        return;
    }
    let (floor, message) = record_method_route(workspace, catalog, Some(table), receiver, &member);
    promote(
        decision,
        reasons,
        floor,
        &message,
        file,
        member_node,
        reachable,
    );
}

#[derive(Debug, Clone, Copy)]
pub(super) struct CallRoutingContext<'a> {
    reachable: bool,
    handler_support: LocalHandlerSupport,
    /// The workspace procedure catalog, for O(1) "same-object procedure"
    /// lookups instead of a full-file tree walk per bare-global call.
    catalog: &'a ProcedureCatalog,
    /// Name of the object whose procedure is being classified.
    object: &'a str,
}

pub(super) fn classify_call(
    workspace: &Workspace,
    resolver: &al_syntax::TypeResolver<'_>,
    node: tree_sitter::Node<'_>,
    source: &[u8],
    file: &std::path::Path,
    outcome: (&mut RoutingDecision, &mut Vec<RoutingReason>),
    context: CallRoutingContext<'_>,
) {
    let (decision, reasons) = outcome;
    let CallRoutingContext {
        reachable,
        handler_support,
        catalog,
        object,
    } = context;
    let mut cursor = node.walk();
    let children: Vec<_> = node.named_children(&mut cursor).collect();
    let (Some(primary), Some(suffix)) = (children.first().copied(), children.last().copied())
    else {
        return;
    };
    let receiver = primary.utf8_text(source).unwrap_or("").unquote_identifier();
    // A variable or parameter named `Page`, `Report` or `Codeunit` is not
    // the platform object of that name.
    let declared = || {
        resolver
            .resolve_type(&receiver, syntax_position(primary, source))
            .is_some()
    };

    // A procedure of the object comes before a builtin, a record method and a
    // field of the same name. The call graph reaches its body.
    let is_own_procedure =
        || catalog.contains_key(&(object.identifier_key(), receiver.identifier_key()));
    if children.len() == 1 {
        if declared() || is_own_procedure() {
            return;
        }
        // A bare method in table code acts on the implicit record, unless it
        // names a field.
        if al_runtime::interpreter::records::supports_record_method(&receiver)
            && workspace
                .file_index
                .object_path_of_kind(object, &["table"])
                .is_some()
            && !al_runtime::interpreter::records::declares_field_in(
                &*workspace.file_index,
                object,
                &receiver,
            )
        {
            promote(
                decision,
                reasons,
                RoutingDecision::InterpRecord,
                &format!("calls supported Record.{receiver}"),
                file,
                primary,
                reachable,
            );
            return;
        }
    }

    // AL permits parameterless built-ins as statements without parentheses
    // (`Commit;`). In that shape the postfix expression has no call suffix.
    if children.len() == 1
        && PLATFORM_GLOBALS
            .iter()
            .any(|global| receiver.eq_ignore_ascii_case(global))
    {
        promote(
            decision,
            reasons,
            RoutingDecision::LiveBc,
            &format!("calls platform operation {receiver}"),
            file,
            primary,
            reachable,
        );
        return;
    }

    if super::chain::is_chain(primary, &children[1..]) {
        let head = resolver
            .resolve_type(&receiver, syntax_position(primary, source))
            .map(|decl| (decl.type_keyword().to_ascii_lowercase(), decl.type_subtype));
        let enum_declared = |type_name: &str| {
            workspace
                .file_index
                .object_path_of_kind(type_name, &["enum"])
                .is_some()
        };
        match super::chain::route(
            primary,
            &children[1..],
            head.as_ref()
                .map(|(kind, subtype)| (kind.as_str(), subtype.as_deref())),
            &enum_declared,
            source,
        ) {
            Ok(super::chain::ChainRoute::Local) => {}
            Ok(super::chain::ChainRoute::Records) => promote(
                decision,
                reasons,
                RoutingDecision::InterpRecord,
                "calls supported Record methods in a chained call",
                file,
                suffix,
                reachable,
            ),
            Err(reason) => promote(
                decision,
                reasons,
                RoutingDecision::LiveBc,
                &reason,
                file,
                suffix,
                reachable,
            ),
        }
        return;
    }

    if suffix.kind() == "call_suffix" {
        if is_own_procedure() {
            return;
        }
        if matches!(
            receiver.to_ascii_lowercase().as_str(),
            "message" | "confirm" | "strmenu" | "hyperlink"
        ) {
            if !handler_support.supports(&receiver) {
                promote(
                    decision,
                    reasons,
                    RoutingDecision::LiveBc,
                    &format!("calls {receiver} without its required configured local test handler"),
                    file,
                    primary,
                    reachable,
                );
            }
            return;
        }
        if PLATFORM_GLOBALS
            .iter()
            .any(|global| receiver.eq_ignore_ascii_case(global))
        {
            promote(
                decision,
                reasons,
                RoutingDecision::LiveBc,
                &format!("calls platform operation {receiver}"),
                file,
                primary,
                reachable,
            );
            return;
        }
        // A bare global call is interpreter-safe only when the interpreter
        // actually implements it: a builtin from the shared catalog
        // (`supports_global_builtin` is the single source of truth).
        // The runtime asks a stub catalog only about a call on its own
        // codeunit. Everything else has no local implementation and must
        // route to LiveBc.
        // In table code a bare record method acts on the implicit Rec.
        if al_runtime::interpreter::records::supports_record_method(&receiver)
            && workspace
                .file_index
                .object_path_of_kind(object, &["table"])
                .is_some()
        {
            let blocker = if receiver.eq_ignore_ascii_case("validate") {
                validate_blocker(workspace, object, suffix, source)
            } else if receiver.eq_ignore_ascii_case("rename") {
                rename_blocker(workspace, catalog, object)
            } else {
                None
            };
            if let Some(blocker) = blocker {
                promote(
                    decision,
                    reasons,
                    RoutingDecision::LiveBc,
                    &blocker,
                    file,
                    primary,
                    reachable,
                );
                return;
            }
            promote(
                decision,
                reasons,
                RoutingDecision::InterpRecord,
                &format!("calls supported Record.{receiver}"),
                file,
                primary,
                reachable,
            );
            return;
        }
        // The local session exposes language 1033, but cannot switch languages.
        let changes_language = matches!(
            receiver.to_ascii_lowercase().as_str(),
            "globallanguage" | "windowslanguage"
        ) && argument_count(suffix) != Some(0);
        if changes_language
            || !al_runtime::interpreter::dispatch::supports_global_builtin(&receiver)
        {
            promote(
                decision,
                reasons,
                RoutingDecision::LiveBc,
                &format!("calls global '{receiver}' that the local interpreter does not implement"),
                file,
                primary,
                reachable,
            );
        }
        return;
    }

    if suffix.kind() == "scope_suffix" {
        let enum_type = if receiver.eq_ignore_ascii_case("enum") {
            children
                .get(1)
                .and_then(|scope| scope.child_by_field_name("member"))
                .and_then(|member| member.utf8_text(source).ok())
                .unwrap_or("")
                .unquote_identifier()
        } else {
            receiver
        };
        if workspace
            .file_index
            .object_path_of_kind(&enum_type, &["enum"])
            .is_none()
        {
            promote(
                decision,
                reasons,
                RoutingDecision::LiveBc,
                &format!(
                    "uses enum '{enum_type}' without a workspace declaration for ordinal resolution"
                ),
                file,
                primary,
                reachable,
            );
        }
        return;
    }

    // `GetText[1]` and `GetCustomer.Name` read the value a procedure returns.
    if matches!(suffix.kind(), "member_suffix" | "index_suffix")
        && !declared()
        && is_own_procedure()
    {
        promote(
            decision,
            reasons,
            RoutingDecision::LiveBc,
            &format!("cannot resolve receiver '{receiver}'; routing conservatively"),
            file,
            primary,
            reachable,
        );
        return;
    }

    if suffix.kind() == "member_suffix" && children.len() == 2 {
        classify_bare_member(
            workspace,
            resolver,
            catalog,
            (primary, suffix),
            &receiver,
            source,
            file,
            (decision, reasons),
            reachable,
        );
        return;
    }
    if !matches!(suffix.kind(), "member_call_suffix" | "scope_call_suffix") {
        return;
    }
    let Some(member_node) = suffix.child_by_field_name("member") else {
        return;
    };
    let method = member_node
        .utf8_text(source)
        .unwrap_or("")
        .unquote_identifier();

    if matches!(
        receiver.to_ascii_lowercase().as_str(),
        "codeunit" | "page" | "report" | "xmlport"
    ) && !declared()
    {
        promote(
            decision,
            reasons,
            RoutingDecision::LiveBc,
            &format!("calls {receiver}.{method} (requires platform dispatch)"),
            file,
            member_node,
            reachable,
        );
        return;
    }

    let Some(decl) = resolver.resolve_type(&receiver, syntax_position(primary, source)) else {
        promote(
            decision,
            reasons,
            RoutingDecision::LiveBc,
            &format!(
                "cannot resolve receiver '{receiver}' for call '{method}'; routing conservatively"
            ),
            file,
            member_node,
            reachable,
        );
        return;
    };
    let type_name = decl.type_keyword().to_ascii_lowercase();
    if type_name == "record" {
        let table = decl.type_subtype.as_deref().unwrap_or("");
        let blocker = if method.eq_ignore_ascii_case("validate") {
            validate_blocker(workspace, table, suffix, source)
        } else if method.eq_ignore_ascii_case("rename") {
            rename_blocker(workspace, catalog, table)
        } else {
            None
        };
        if let Some(blocker) = blocker {
            promote(
                decision,
                reasons,
                RoutingDecision::LiveBc,
                &blocker,
                file,
                member_node,
                reachable,
            );
            return;
        }
    }
    if type_name == "record" {
        let (floor, message) = record_method_route(
            workspace,
            catalog,
            decl.type_subtype.as_deref(),
            &receiver,
            &method,
        );
        promote(
            decision,
            reasons,
            floor,
            &message,
            file,
            member_node,
            reachable,
        );
    } else if type_name == "list" {
        let blocker = if !al_runtime::interpreter::records::supports_list_method(&method) {
            Some(format!(
                "calls unsupported List.{method} (requires BC semantics)"
            ))
        } else if method.eq_ignore_ascii_case("getrange") && argument_count(suffix) == Some(3) {
            Some("calls List.GetRange with a var result list (requires BC semantics)".to_string())
        } else {
            None
        };
        if let Some(blocker) = blocker {
            promote(
                decision,
                reasons,
                RoutingDecision::LiveBc,
                &blocker,
                file,
                member_node,
                reachable,
            );
        }
    } else if type_name == "codeunit" {
        if let Some(message) =
            codeunit_method_blocker(workspace, decl.type_subtype.as_deref(), &method)
        {
            promote(
                decision,
                reasons,
                RoutingDecision::LiveBc,
                &message,
                file,
                member_node,
                reachable,
            );
        }
    } else if let Some(kind) = json_kind(&type_name) {
        if !al_runtime::interpreter::json::supports_json_method(kind, &method) {
            promote(
                decision,
                reasons,
                RoutingDecision::LiveBc,
                &format!(
                    "calls unsupported {}.{method} (requires BC semantics)",
                    decl.type_name
                ),
                file,
                member_node,
                reachable,
            );
        } else if method.eq_ignore_ascii_case("selecttoken") {
            if let Some(blocker) = selecttoken_blocker(suffix, source) {
                promote(
                    decision,
                    reasons,
                    RoutingDecision::LiveBc,
                    &blocker,
                    file,
                    member_node,
                    reachable,
                );
            }
        }
    } else if type_name == "textbuilder" {
        if !al_runtime::interpreter::records::supports_textbuilder_method(&method) {
            promote(
                decision,
                reasons,
                RoutingDecision::LiveBc,
                &format!("calls unsupported TextBuilder.{method} (requires BC semantics)"),
                file,
                member_node,
                reachable,
            );
        }
    } else if type_name.starts_with("text") || type_name.starts_with("code") {
        if !al_runtime::interpreter::records::supports_text_method(&method) {
            promote(
                decision,
                reasons,
                RoutingDecision::LiveBc,
                &format!("calls unsupported Text.{method} (requires BC semantics)"),
                file,
                member_node,
                reachable,
            );
        }
    } else if type_name == "dictionary" {
        if !al_runtime::interpreter::records::supports_dict_method(&method) {
            promote(
                decision,
                reasons,
                RoutingDecision::LiveBc,
                &format!("calls unsupported Dictionary.{method} (requires BC semantics)"),
                file,
                member_node,
                reachable,
            );
        }
    } else if type_name == "enum" {
        let subtype = decl.type_subtype.as_deref().unwrap_or("").trim();
        let declared = workspace
            .file_index
            .object_path_of_kind(subtype, &["enum"])
            .is_some();
        if !declared || !al_runtime::interpreter::enums::supports_enum_method(&method) {
            promote(
                decision,
                reasons,
                RoutingDecision::LiveBc,
                &if declared {
                    format!("calls unsupported Enum.{method} (requires BC semantics)")
                } else {
                    format!("calls {receiver}.{method} on enum '{subtype}' without a workspace declaration")
                },
                file,
                member_node,
                reachable,
            );
        }
    } else if PLATFORM_TYPES
        .iter()
        .any(|platform| type_name.eq_ignore_ascii_case(platform))
        || matches!(type_name.as_str(), "page" | "report" | "xmlport" | "query")
    {
        promote(
            decision,
            reasons,
            RoutingDecision::LiveBc,
            &format!(
                "calls {receiver}.{method} on platform type {}",
                decl.type_name
            ),
            file,
            member_node,
            reachable,
        );
    } else {
        promote(
            decision,
            reasons,
            RoutingDecision::LiveBc,
            &unverified_type_message(&receiver, &method, &decl.type_name),
            file,
            member_node,
            reachable,
        );
    }
}

/// The reason for a call on a type the local runtime has no verified method
/// set for.
fn unverified_type_message(receiver: &str, method: &str, type_name: &str) -> String {
    format!(
        "calls {receiver}.{method} on type '{type_name}' outside the verified local runtime capability set"
    )
}

/// The reason a method of a codeunit variable cannot run locally, or `None`
/// when a workspace body or a native stub answers it.
fn codeunit_method_blocker(
    workspace: &Workspace,
    subtype: Option<&str>,
    method: &str,
) -> Option<String> {
    let subtype = subtype.unwrap_or("").trim();
    let has_local_body = (!subtype.is_empty())
        .then(|| {
            workspace
                .file_index
                .object_path_of_kind(subtype, &["codeunit"])
        })
        .flatten()
        .and_then(|path| {
            workspace
                .file_index
                .get_cached_parse(&path)
                .map(|parsed| (path, parsed))
        })
        .is_some_and(|(path, (text, tree))| {
            let scope = object_scope(workspace, &path, &tree, subtype);
            find_callable_node(scope, text.as_bytes(), method).is_some()
        });
    let has_stub = !subtype.is_empty() && al_runtime::stubs::is_supported(subtype, method);
    if has_local_body || has_stub {
        return None;
    }
    Some(format!(
        "calls Codeunit '{}'.{method} without an executable workspace body or native stub",
        if subtype.is_empty() {
            "<unspecified>"
        } else {
            subtype
        }
    ))
}

pub(super) fn split_type_reference(raw: &str) -> (String, Option<String>) {
    let raw = raw.trim().trim_end_matches(';').trim();
    let split = raw.find(char::is_whitespace).unwrap_or(raw.len());
    let kind = raw[..split].unquote_identifier().into_owned();
    let mut subtype = raw[split..].unquote_identifier().into_owned();
    if subtype.to_ascii_lowercase().ends_with(" temporary") {
        subtype.truncate(subtype.len() - " temporary".len());
        subtype = subtype.trim_end().unquote_identifier().into_owned();
    }
    (kind, (!subtype.is_empty()).then_some(subtype))
}

/// The resolver position of `node`'s start.
fn syntax_position(node: tree_sitter::Node<'_>, source: &[u8]) -> al_syntax::SyntaxPosition {
    let point = node.start_position();
    let line = std::str::from_utf8(source)
        .ok()
        .and_then(|text| text.lines().nth(point.row))
        .unwrap_or("");
    al_syntax::SyntaxPosition {
        line: point.row as u32,
        character: al_syntax::byte_col_to_utf16_col(line, point.column),
    }
}

pub(super) fn promote(
    decision: &mut RoutingDecision,
    reasons: &mut Vec<RoutingReason>,
    floor: RoutingDecision,
    message: &str,
    file: &std::path::Path,
    node: tree_sitter::Node<'_>,
    reachable: bool,
) {
    *decision = (*decision).max(floor);
    let message = if reachable {
        format!("reachable procedure {message}")
    } else {
        message.to_string()
    };
    push_reason(
        reasons,
        RoutingReason {
            message,
            file: Some(file.to_string_lossy().into_owned()),
            line: Some(node.start_position().row as u32 + 1),
        },
    );
}

/// Add a reason unless the same one is already given for the same file: two
/// `Cust: Record Customer` declarations are one reason, not two.
pub(super) fn push_reason(reasons: &mut Vec<RoutingReason>, reason: RoutingReason) {
    if !reasons
        .iter()
        .any(|given| given.message == reason.message && given.file == reason.file)
    {
        reasons.push(reason);
    }
}

/// The root node of the tree containing `node` (walks up the parent chain).
pub(super) fn find_callable_node<'a>(
    root: tree_sitter::Node<'a>,
    source: &[u8],
    name: &str,
) -> Option<tree_sitter::Node<'a>> {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if matches!(
            node.kind(),
            "procedure_declaration" | "trigger_declaration" | "event_declaration"
        ) {
            if node
                .child_by_field_name("name")
                .and_then(|n| n.utf8_text(source).ok())
                .is_some_and(|n| n.unquote_identifier().is_identifier(name))
            {
                return Some(node);
            }
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    None
}
