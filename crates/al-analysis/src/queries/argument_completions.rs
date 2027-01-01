//! Completion at an AL call argument or assignment. Field designators bind
//! against the record. Value arguments take candidates from every compatible
//! overload. An unknown expected type leaves ordinary completion available.

use al_emit::type_text::{ConversionContext, TypeShape};
use al_syntax::IdentifierText;
use al_workspace::{Workspace, WorkspaceStateError};
use url::Url;

use super::call_context::{accepts_array, CallContext, ValueEdit};
use super::completions::{
    append_overloads, builtin_item, from_lsp_completion, needs_quoting, procedure_item,
    quoted_name, CompletionEntry, CompletionKind,
};
use super::{property_completions, signature, Position};
use crate::resolution;
use crate::resolution::{CompletionCandidate, CompletionCandidateKind};

type Items = Result<Option<Vec<CompletionEntry>>, WorkspaceStateError>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    Document,
    Workspace,
}

impl Scope {
    // Variables and functions for scalar values come from the current
    // document and AL's catalogue. Other types may need indexed declarations.
    fn can_list_values(self, ty: &str) -> bool {
        self == Scope::Workspace
            || matches!(
                TypeShape::parse(ty).keyword(),
                "Boolean"
                    | "Date"
                    | "DateTime"
                    | "Time"
                    | "Duration"
                    | "DateFormula"
                    | "Integer"
                    | "BigInteger"
                    | "Decimal"
                    | "Byte"
                    | "Char"
                    | "Text"
                    | "Code"
                    | "Guid"
            )
    }
}

pub(super) fn argument_items(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    position: Position,
    scope: Scope,
) -> Items {
    let Some(prefix) = al_syntax::context::prefix_at(text, position.line, position.character)
    else {
        return Ok(None);
    };
    let Some(edit) = ValueEdit::at(text, prefix.len()) else {
        return Ok(None);
    };
    let assignment = resolution::access_path::before_assignment(edit.before);
    let cached = super::completions::cached_parse(workspace, uri, text);
    let call = if assignment.is_none() {
        let tree = cached.as_ref().map(|(_, tree)| tree);
        let Some(call) = al_syntax::context::call_site_with_tree(edit.before, tree) else {
            return Ok(None);
        };
        // A parameter constrains the whole expression. It does not constrain
        // the next operand of a comparison or an arithmetic operation.
        if !al_syntax::context::is_partial_value(call.current_argument) {
            return Ok(None);
        }
        Some(call)
    } else {
        None
    };
    let Some((source, tree)) =
        cached.or_else(|| al_source::parsing::get_or_parse(&workspace.documents, uri))
    else {
        return Ok(None);
    };
    // Offsets in the call refer to this exact prefix. A concurrent edit may
    // have replaced the tree since the request acquired its source text.
    if !std::ptr::eq(source.as_str(), text) && source.as_str() != text {
        return Ok(None);
    }
    let site = CallContext::new(workspace, uri, &source, &tree, position);
    let assignment = assignment.and_then(|lhs| resolution::access_path::value_path(&tree, lhs));
    let anchor = assignment
        .and_then(|target| {
            tree.root_node()
                .descendant_for_byte_range(target.start, target.start + target.text.len())
        })
        .or_else(|| call.as_ref().and_then(|call| site.call_node(call)));
    let variables = std::cell::LazyCell::new(|| site.visible_variables(anchor, scope));
    let score = site.edit_score(Some(&edit));
    let mut items = value_items(
        &site,
        assignment,
        call,
        scope,
        None,
        |ty, context, owner| match variables.as_ref().map_err(|err| *err)? {
            Some(vars) => site.values(ty, context, vars, owner, &score, edit.arguments.is_some()),
            None => Ok(None),
        },
    )?;
    if edit.arguments.is_some() {
        if let Some(items) = &mut items {
            items.retain(|item| {
                matches!(item.kind, CompletionKind::Function | CompletionKind::Method)
            });
        }
    }
    Ok(items)
}

/// Only constrain a whole value. A comparison, another suffix, or a later
/// operand may change the type of the expression containing this member.
pub(super) fn member_value_items(
    site: &CallContext<'_>,
    edit: Option<&ValueEdit<'_>>,
    members: &[CompletionCandidate],
) -> Items {
    let Some(edit) = edit else {
        return Ok(None);
    };
    let (before, receiver) = if let Some(receiver) = resolution::access_path::completion_receiver(
        site.tree,
        site.text,
        site.position,
        &site.resolver,
    ) {
        (
            &site.text[..receiver.postfix.start_byte()],
            std::borrow::Cow::Borrowed(receiver.text(site.text).unwrap_or_default()),
        )
    } else {
        let Some((receiver, _)) = resolution::receiver_chain_before(site.text, site.position)
        else {
            return Ok(None);
        };
        let Some(before) = edit
            .before
            .trim_end()
            .strip_suffix('.')
            .and_then(|s| s.trim_end().strip_suffix(&receiver))
        else {
            return Ok(None);
        };
        (before, std::borrow::Cow::Owned(receiver))
    };
    let assignment = resolution::access_path::before_assignment(before)
        .and_then(|lhs| resolution::access_path::value_path(site.tree, lhs));
    let call = if assignment.is_none() {
        let Some(call) = al_syntax::context::call_site_with_tree(before, Some(site.tree)) else {
            return Ok(None);
        };
        if !call.current_argument.is_empty() && !call.current_argument.eq_ignore_ascii_case("not") {
            return Ok(None);
        }
        Some(call)
    } else {
        None
    };
    value_items(
        site,
        assignment,
        call,
        Scope::Workspace,
        Some((&receiver, members)),
        |ty, context, _| {
            // Open-rank intrinsic parameters (array[]) have no explicit dimensions.
            let array = resolution::type_text::split_array_element(ty).is_some();
            let mut expected = TypeShape::parse(ty);
            site.qualify_subject(&mut expected);
            let known = expected.accepts_value(&expected, context) == Some(true);
            let accepts = |member: &&CompletionCandidate| {
                let method = match member.kind {
                    CompletionCandidateKind::Method { call_score }
                        if call_score.is_none() || context == ConversionContext::VarArgument =>
                    {
                        return false
                    }
                    CompletionCandidateKind::Method { .. } => true,
                    _ if edit.arguments.is_some() => return false,
                    _ => false,
                };
                let Some(detail) = member.detail.as_deref() else {
                    return !known;
                };
                let ty = if method {
                    let Some(ret) = resolution::type_text::extract_return_type(detail) else {
                        // Name-only fallback methods can still be browsed
                        // when the caller has no known value type.
                        return !known
                            && al_syntax::context::scan_signature(detail, |_, _, _| {}).is_none();
                    };
                    ret
                } else {
                    detail
                };
                let mut actual = TypeShape::parse(ty);
                if expected.subject.is_some()
                    && expected.keyword().eq_ignore_ascii_case(actual.keyword())
                {
                    site.qualify_subject(&mut actual);
                }
                if array {
                    return accepts_array(&expected, &actual);
                }
                if !expected.option_members.is_empty() {
                    return same_option(&expected, &actual);
                }
                if implicit_enum_conversion(&expected, &actual) {
                    return false;
                }
                // Unlike an unfinished operand used to select an overload,
                // a suggestion for a known target must actually fit.
                site.scalar_compatibility(&expected, &actual, context)
                    .unwrap_or(!known)
            };
            Ok(Some(
                members
                    .iter()
                    .filter(accepts)
                    .cloned()
                    .map(from_lsp_completion)
                    .collect(),
            ))
        },
    )
}

// alc accepts integer/enum conversions but reports AL0603. Suppress
// those choices in value menus only. An expression the user has already
// written still participates in overload resolution.
fn implicit_enum_conversion(expected: &TypeShape, actual: &TypeShape) -> bool {
    if actual.keyword().eq_ignore_ascii_case("Enum") {
        let target = expected.keyword();
        target.eq_ignore_ascii_case("Integer") || target.eq_ignore_ascii_case("BigInteger")
    } else {
        expected.subject.is_some() && expected.keyword().eq_ignore_ascii_case("Enum")
    }
}

// Options have no named type. An ordinal can compile against unrelated
// lists, but it is only a useful suggestion when the names match in order.
fn same_option(expected: &TypeShape, actual: &TypeShape) -> bool {
    actual.dimensions.is_empty()
        && expected.option_members.len() == actual.option_members.len()
        && expected
            .option_members
            .iter()
            .zip(&actual.option_members)
            .all(|(a, b)| a.is_identifier(b))
}

fn field_designators(
    site: &CallContext<'_>,
    record: &signature::RecordCall<'_>,
    member: Option<(&str, &[CompletionCandidate])>,
) -> Result<Vec<CompletionEntry>, WorkspaceStateError> {
    if let Some((qualifier, members)) = member {
        if !record.owns_field(site, qualifier) {
            return Ok(Vec::new());
        }
        return Ok(members
            .iter()
            .filter(|item| item.kind == CompletionCandidateKind::Field)
            .cloned()
            .map(from_lsp_completion)
            .collect());
    }
    // In a table's own SetRange, a variable can hide the field even in
    // the first argument. A page's implicit WITH already binds the field.
    let hidden = if matches!(record.owner, signature::RecordOwner::Table) {
        site.resolver
            .variables_at(site.position.into())
            .into_iter()
            .map(|var| var.name.identifier_key())
            .collect::<std::collections::HashSet<_>>()
    } else {
        std::collections::HashSet::new()
    };
    Ok(resolution::completion::field_items(
        site.workspace,
        &record.receiver,
        (site.uri, site.position),
    )?
    .into_iter()
    .map(|field| {
        let mut item = from_lsp_completion(field);
        if item.insert_text.is_none() && super::rename::needs_quoting(&item.label) {
            item.insert_text = Some(format!("\"{}\"", item.label));
        }
        if !hidden.is_empty() && hidden.contains(&item.label.identifier_key()) {
            item.insert_text = Some(format!(
                "Rec.{}",
                item.insert_text.as_deref().unwrap_or(&item.label)
            ));
        }
        item
    })
    .collect())
}

fn field_owner(
    site: &CallContext<'_>,
    record: &signature::RecordCall<'_>,
    call: &al_syntax::context::CallSite<'_>,
) -> Result<Option<String>, WorkspaceStateError> {
    let field = call.first_argument;
    if resolution::type_text::split_last(field, ".").is_none() {
        match &record.owner {
            signature::RecordOwner::Qualified(owner) => {
                return Ok(Some(format!("{owner}.{field}")))
            }
            signature::RecordOwner::Implicit
                if site
                    .resolver
                    .resolve_type(&field.unquote_identifier(), site.position.into())
                    .is_some() =>
            {
                // Report data items need not have a corresponding Rec.
                let rec = site.resolve_text("Rec")?;
                return Ok(rec
                    .filter(|ty| {
                        ty.type_name.is_identifier("Record")
                            && ty.type_subtype == record.receiver.type_subtype
                    })
                    .map(|_| format!("Rec.{field}")));
            }
            _ => {}
        }
    }
    Ok(Some(field.to_owned()))
}

fn value_items(
    site: &CallContext<'_>,
    assignment: Option<resolution::access_path::ValuePath<'_>>,
    call: Option<al_syntax::context::CallSite<'_>>,
    scope: Scope,
    member: Option<(&str, &[CompletionCandidate])>,
    values: impl Fn(&str, ConversionContext, Option<&str>) -> Items,
) -> Items {
    let position = site.position;
    if let Some(path) = assignment {
        let (target, start) = (path.text, path.start);
        // Keep a bare variable's declared qualification. Formatting its
        // decoded subtype again would quote the namespace as part of the name.
        if path.chain.is_none() && resolution::type_text::split_last(target, ".").is_none() {
            use resolution::members::{AccessTarget, MemberAccess};
            if scope == Scope::Workspace {
                match site.value_field(target, start)? {
                    Some(AccessTarget::Member {
                        via: MemberAccess::ScopedField(field),
                        ..
                    }) => {
                        let Some(ty) = field.type_info else {
                            return Ok(None);
                        };
                        let ty = resolution::type_text::format_type_detail(
                            &ty.type_name,
                            ty.type_subtype.as_deref(),
                        );
                        return values(&ty, ConversionContext::Assignment, Some(target));
                    }
                    Some(_) => return Ok(None),
                    None => {}
                }
            }
            if let Some(variable) = site
                .resolver
                .resolve_type(&target.unquote_identifier(), position.into())
            {
                let ty = resolution::type_text::variable_type_detail(&variable);
                if !scope.can_list_values(&ty)
                    || (scope == Scope::Document
                        && site
                            .tree
                            .root_node()
                            .descendant_for_byte_range(start, start + target.len())
                            .is_some_and(|node| {
                                al_syntax::binding::with_records(node).next().is_some()
                                    || (variable.scope == al_syntax::VariableScope::Global
                                        && !site.resolver.implicit_records(node).is_empty())
                            }))
                {
                    return Ok(None);
                }
                return values(&ty, ConversionContext::Assignment, Some(target));
            }
        }
        if scope == Scope::Document {
            return Ok(None);
        }
        use super::receivers::ChainValue;
        let expected = match path.chain {
            Some(chain) => match site.chain_value(chain)? {
                Some(ChainValue::Bound { ty, writable: true }) => Some(ty),
                Some(ChainValue::Inaccessible) => return Ok(Some(Vec::new())),
                _ => None,
            },
            None => site.resolve_text(target)?,
        };
        let Some(expected) = expected else {
            return Ok(None);
        };
        let ty = resolution::type_text::format_type_detail(
            &expected.type_name,
            expected.type_subtype.as_deref(),
        );
        return values(&ty, ConversionContext::Assignment, Some(target));
    }
    let Some(call) = call else { return Ok(None) };
    let method = call.name.unquote_identifier();
    let index = call.active_parameter;
    let field_arg = al_syntax::binding::takes_field_argument(&method, index);
    let field_value = signature::takes_field_value(&method, index);
    if field_arg || field_value {
        if scope == Scope::Document {
            return Ok(None);
        }
        if let Some(mut record) = signature::record_call(site, &call)? {
            let mut items: Vec<_> = if field_arg {
                field_designators(site, &record, member)?
            } else {
                let Some(ty) = record.bind_field(site, &call)? else {
                    return site.signature_values(&call, &record.overloads, scope, &values);
                };
                let owner = if al_syntax::type_resolver::option_keyword(&ty).is_some() {
                    field_owner(site, &record, &call)?
                } else {
                    None
                };
                let Some(mut field_values) =
                    values(&ty, ConversionContext::Argument, owner.as_deref())?
                else {
                    return Ok(None);
                };
                if method.is_identifier("TestField") {
                    field_values.extend(
                        values("ErrorInfo", ConversionContext::Argument, None)?.unwrap_or_default(),
                    );
                }
                field_values
            };
            // The intrinsic competes even with a single declared overload.
            // Only a closed call with later arguments proves the full arity.
            if !record.overloads.is_empty() {
                if let Some(args) = site.other_arguments(&call) {
                    record.overloads.retain(|sig| sig.accepts_arity(args.len()));
                }
            }
            record
                .overloads
                .retain(|sig| sig.parameter_at(index as usize).is_some());
            if !record.overloads.is_empty() {
                let Some(extra) =
                    site.signature_values(&call, &record.overloads, scope, &values)?
                else {
                    return Ok(None);
                };
                items.extend(extra);
            }
            return Ok(Some(items));
        }
    }
    let builtins = match scope {
        Scope::Workspace => Some(signature::builtin_types(site.workspace)?),
        Scope::Document => None,
    };
    let Some(help) = signature::help_at(site, &call, builtins.as_ref().map(|b| b.as_slice()))
    else {
        return Ok(None);
    };
    site.signature_values(&call, &help.signatures, scope, &values)
}

impl CallContext<'_> {
    /// Bind each bare name before testing the type of any overload. A
    /// variable hidden by a field is unsafe both as a value and as the
    /// qualifier of a generated Option expression.
    fn visible_variables(
        &self,
        anchor: Option<tree_sitter::Node<'_>>,
        scope: Scope,
    ) -> Result<Option<Vec<al_syntax::VariableDecl>>, WorkspaceStateError> {
        use al_syntax::VariableScope::Global;
        use std::collections::HashSet;

        let mut variables = self.resolver.variables_at(self.position.into());
        let mut seen = HashSet::with_capacity(variables.len());
        variables.retain(|var| seen.insert(var.name.identifier_key()));
        let Some(node) = anchor else {
            return Ok(Some(variables));
        };
        let has_globals = variables.iter().any(|var| var.scope == Global);
        let mut hide = |receiver: &resolution::ResolvedType,
                        globals_only: bool|
         -> Result<(), WorkspaceStateError> {
            let fields = resolution::completion::field_items(
                self.workspace,
                receiver,
                (self.uri, self.position),
            )?
            .into_iter()
            .map(|field| field.label.identifier_key())
            .collect::<HashSet<_>>();
            variables.retain(|var| {
                (globals_only && var.scope != Global)
                    || !fields.contains(&var.name.identifier_key())
            });
            Ok(())
        };
        // An explicit WITH hides even local variables. Implicit page and
        // report records only hide globals, and respect NoImplicitWith.
        for value in al_syntax::binding::with_records(node) {
            if scope == Scope::Document {
                return Ok(None);
            }
            if let Ok(expr) = value.utf8_text(self.text.as_bytes()) {
                if let Some(receiver) = self
                    .resolve_text(expr)?
                    .filter(|ty| ty.type_name.is_identifier("Record"))
                {
                    hide(&receiver, false)?;
                }
            }
        }
        if has_globals {
            if scope == Scope::Document {
                if !self.resolver.implicit_records(node).is_empty() {
                    return Ok(None);
                }
            } else {
                for table in resolution::members::implicit_tables(
                    self.workspace,
                    self.uri,
                    &self.resolver,
                    node,
                ) {
                    hide(&resolution::members::record_type(table), true)?;
                }
            }
        }
        Ok(Some(variables))
    }

    fn signature_values(
        &self,
        call: &al_syntax::context::CallSite<'_>,
        signatures: &[signature::SignatureInfo],
        scope: Scope,
        values: &impl Fn(&str, ConversionContext, Option<&str>) -> Items,
    ) -> Items {
        // A known empty parameter list has no values to offer. Falling back
        // to general completion would suggest even unrelated records here.
        if call.active_parameter == 0
            && !signatures.is_empty()
            && signatures.iter().all(|s| s.parameters.is_empty())
        {
            return Ok(Some(Vec::new()));
        }
        let mut seen = std::collections::HashSet::new();
        let mut items = Vec::new();
        for candidate in self.matching_signatures(call, signatures) {
            let Some(arg) = signatures[candidate].parameter_at(call.active_parameter as usize)
            else {
                continue;
            };
            if !scope.can_list_values(&arg.type_name) {
                return Ok(None);
            }
            if !seen.insert((arg.type_name.identifier_key(), arg.is_var)) {
                continue;
            }
            let context = if arg.is_var {
                ConversionContext::VarArgument
            } else {
                ConversionContext::Argument
            };
            let paired =
                if arg.type_name == "array[] of Joker" && call.name.is_identifier("CopyArray") {
                    self.other_array_type(call)
                } else {
                    None
                };
            let ty = paired.as_deref().unwrap_or(&arg.type_name);
            // The compiler declares CompressArray as Text[], but accepts
            // Code and Char as well. HttpHeaders.GetValues does not.
            let extra: &[&str] =
                if ty == "array[] of Text" && call.name.is_identifier("CompressArray") {
                    &["array[] of Code", "array[] of Char"]
                } else {
                    &[]
                };
            for expected in std::iter::once(ty).chain(extra.iter().copied()) {
                let Some(entries) = values(expected, context, None)? else {
                    return Ok(None);
                };
                items.extend(entries);
            }
        }
        Ok((!seen.is_empty()).then_some(items))
    }

    fn values(
        &self,
        ty: &str,
        context: ConversionContext,
        variables: &[al_syntax::VariableDecl],
        owner: Option<&str>,
        score: &impl Fn(resolution::completion::Callable<'_>) -> Option<usize>,
        replacing_call: bool,
    ) -> Items {
        let mut expected = TypeShape::parse(ty);
        self.qualify_subject(&mut expected);
        let array = resolution::type_text::split_array_element(ty).is_some();
        if array && context == ConversionContext::Assignment {
            // Direct assignment of whole arrays is invalid (AL0145).
            return Ok(None);
        }
        let boolean = !array && expected.keyword().eq_ignore_ascii_case("Boolean");
        let option = !array && !expected.option_members.is_empty();
        let is_enum =
            !array && expected.keyword().eq_ignore_ascii_case("Enum") && expected.subject.is_some();
        let system_option = !array
            && !boolean
            && !is_enum
            && !option
            && self
                .workspace
                .semantic_cache
                .read()
                .map_err(|_| WorkspaceStateError::Poisoned {
                    component: "semantic_cache",
                })?
                .get_type(ty)
                .is_some_and(|t| !t.enum_values.is_empty());
        let finite = boolean || is_enum || system_option || option;
        if !array && !finite && expected.accepts_value(&expected, context) != Some(true) {
            // Variant, Joker and incomplete declarations have no closed set.
            return Ok(None);
        }
        let compatible = |value: &str| {
            if array && resolution::type_text::split_array_element(value).is_none() {
                return false;
            }
            let mut candidate = TypeShape::parse(value);
            if expected.subject.is_some()
                && expected.keyword().eq_ignore_ascii_case(candidate.keyword())
            {
                self.qualify_subject(&mut candidate);
            }
            if array {
                return accepts_array(&expected, &candidate);
            }
            if option {
                return same_option(&expected, &candidate);
            }
            if finite {
                // Only the named enum's own members are useful suggestions,
                // even when the compiler can convert arbitrary integers.
                return candidate.dimensions.is_empty()
                    && expected.overload_key() == candidate.overload_key();
            }
            !implicit_enum_conversion(&expected, &candidate)
                && expected.accepts_value(&candidate, context) == Some(true)
        };
        let by_ref = context == ConversionContext::VarArgument;
        let mut items = Vec::new();
        if !by_ref && boolean {
            items = property_completions::booleans();
        } else if !by_ref && (is_enum || system_option || option) {
            let resolved = resolution::type_text::parse_type_expr(ty);
            let scope = if option {
                // AL uses a variable or field as the qualifier, never
                // Option::Value. Do not duplicate a call or an array index
                // to manufacture a second evaluation of the receiver.
                if let Some(owner) = owner.filter(|owner| self.can_repeat_option_owner(owner)) {
                    Some(owner.to_owned())
                } else {
                    variables
                        .iter()
                        .find(|var| compatible(&var.type_name))
                        .map(|var| quoted_name(&var.name))
                }
            } else if let Some(name) = resolved.type_subtype.as_deref() {
                let path = if name.contains('.') {
                    name.to_owned()
                } else {
                    quoted_name(name)
                };
                Some(format!("Enum::{path}"))
            } else {
                Some(ty.to_owned())
            };
            if let Some(scope) = scope {
                for candidate in resolution::enum_completion_items(
                    self.workspace,
                    &resolved,
                    Some((self.uri, self.position)),
                )? {
                    let mut item = from_lsp_completion(candidate);
                    let member = item.insert_text.as_deref().unwrap_or(&item.label);
                    item.insert_text = Some(format!("{scope}::{member}"));
                    items.push(item);
                }
            } else {
                // An inline Option parameter can have no qualifier in the
                // caller. AL accepts the ordinal by value. Count gaps before
                // dropping unnamed members, and show the number in the menu.
                for (ordinal, name) in expected.option_members.iter().enumerate() {
                    if !name.is_empty() {
                        items.push(CompletionEntry {
                            label: name.clone(),
                            kind: CompletionKind::EnumMember,
                            detail: Some(format!("Option {ordinal}")),
                            documentation: None,
                            insert_text: Some(ordinal.to_string()),
                            sort_text: None,
                            deprecated: false,
                        });
                    }
                }
            }
        }
        for variable in variables {
            if by_ref && variable.scope == al_syntax::type_resolver::VariableScope::SelfImplicit {
                continue;
            }
            let candidate = resolution::type_text::variable_type_detail(variable);
            if compatible(&candidate) {
                items.push(CompletionEntry {
                    insert_text: needs_quoting(&variable.name).then(|| quoted_name(&variable.name)),
                    sort_text: Some(format!("0_{}", variable.name)),
                    deprecated: false,
                    label: variable.name.clone(),
                    kind: CompletionKind::Variable,
                    detail: Some(candidate),
                    documentation: None,
                });
            }
        }
        if !by_ref {
            let mut ranked = Vec::new();
            for procedure in self.procedures() {
                if !procedure
                    .detail
                    .as_deref()
                    .and_then(resolution::type_text::extract_return_type)
                    .is_some_and(compatible)
                {
                    continue;
                }
                let declaration = self.procedure_node(procedure);
                if let Some(exact) = score(resolution::completion::Callable::Source(
                    procedure,
                    declaration,
                )) {
                    ranked.push((
                        Some(exact),
                        procedure_item(procedure, declaration, self.text),
                    ));
                }
            }
            append_overloads(&mut items, &mut ranked);
            // Explicit parentheses rule out every literal. Otherwise keep
            // small finite domains free of unrelated functions like Confirm.
            if !finite || replacing_call {
                let types = signature::builtin_types(self.workspace)?;
                let deprecated =
                    resolution::globals::deprecation_check(self.workspace, Some(self.uri));
                for function in resolution::globals::functions(&types, self.target()) {
                    if function.return_type().is_some_and(compatible) {
                        if let Some(exact) =
                            score(resolution::completion::Callable::Builtin(function))
                        {
                            ranked
                                .push((Some(exact), builtin_item(function, deprecated(function))));
                        }
                    }
                }
                append_overloads(&mut items, &mut ranked);
            }
        }
        Ok(Some(items))
    }

    fn can_repeat_option_owner(&self, owner: &str) -> bool {
        // Even a bare index can evaluate a function. Avoid copying comments
        // and line breaks into the new expression as well.
        if owner.ends_with(']')
            || owner.contains('\n')
            || owner.contains("/*")
            || owner.contains("//")
        {
            return false;
        }
        let Some((lhs, _)) = resolution::type_text::split_last(owner, ".") else {
            return true;
        };
        let lhs = lhs.trim();
        let name = lhs.unquote_identifier();
        if name.is_identifier("Rec") || name.is_identifier("xRec") || name.is_identifier("this") {
            return true;
        }
        if let Some((prefix, field)) = resolution::type_text::split_last(lhs, ".") {
            return prefix.trim().is_identifier("this")
                && self
                    .resolver
                    .variables_at(self.position.into())
                    .iter()
                    .any(|var| {
                        var.scope == al_syntax::VariableScope::Global
                            && var.name.is_identifier(&field.trim().unquote_identifier())
                    });
        }
        self.resolver
            .resolve_type(&name, self.position.into())
            .is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queries::completions::completions_native;

    fn complete(ws: &Workspace, call: &str) -> Vec<CompletionEntry> {
        complete_with(ws, call, "")
    }

    fn complete_with(ws: &Workspace, call: &str, declarations: &str) -> Vec<CompletionEntry> {
        complete_with_variables(ws, call, declarations, "")
    }

    fn complete_with_variables(
        ws: &Workspace,
        call: &str,
        declarations: &str,
        variables: &str,
    ) -> Vec<CompletionEntry> {
        complete_source(ws, &caller_source(call, declarations, variables))
    }

    fn complete_indexed(ws: &Workspace, call: &str, declarations: &str) -> Vec<CompletionEntry> {
        let source = caller_source(call, declarations, "");
        ws.file_index
            .add_file("/test/calls.al".into(), source.replace('|', ""));
        complete_source(ws, &source)
    }

    fn caller_source(call: &str, declarations: &str, variables: &str) -> String {
        format!(
            r#"namespace Example.Tools;

codeunit 50100 Caller
{{
    local procedure SetFlag(Flag: Boolean) begin end;
    local procedure ReadFlag(var Flag: Boolean) begin end;
    local procedure Choose(Value: Enum "Test Status") begin end;
    local procedure Send(Value: Boolean) begin end;
    local procedure Send(Value: Integer) begin end;
    local procedure PickDate(Value: Date) begin end;
    local procedure WriteDate(var Value: Date) begin end;
    local procedure PickText(Value: Text) begin end;
    local procedure WriteCode(var Value: Code[20]) begin end;
    local procedure PickNumber(Value: Decimal) begin end;
    local procedure ChangeNumber(var Value: Integer) begin end;
    local procedure PickCustomer(Value: Record Customer) begin end;
    local procedure NextDue(): Date begin exit(Today()); end;
    {declarations}
    local procedure RunTest()
    var
        Cust: Record Customer;
        Enabled: Boolean;
        Amount: Integer;
        Price: Decimal;
        Due: Date;
        BigQty: BigInteger;
        ShipCode: Code[20];
        CaptionText: Text;
        DescriptionLabel: Label 'Ship';
        TempCust: Record Customer temporary;
        Inventory: Record Item;
        State: Enum "Test Status";
        {variables}
    begin
        {call};
    end;
}}"#
        )
    }

    fn complete_source(ws: &Workspace, text: &str) -> Vec<CompletionEntry> {
        let (before, _) = text.split_once('|').unwrap();
        let position = Position {
            line: before.matches('\n').count() as u32,
            character: before.rsplit('\n').next().unwrap().encode_utf16().count() as u32,
        };
        let uri = Url::parse("file:///test/calls.al").unwrap();
        ws.documents
            .replace_or_open(uri.clone(), text.replace('|', ""))
            .unwrap();
        completions_native(ws, &uri, position).unwrap()
    }

    fn labels(items: &[CompletionEntry]) -> Vec<&str> {
        let mut labels = items
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>();
        labels.sort_unstable();
        labels
    }

    fn printer_calls(namespace: &str, imports: &str, call: &str) -> Vec<CompletionEntry> {
        use al_symbols::{ObjectKind, SymbolEntry};
        let ws = Workspace::new();
        let device = |id, ns: &str| SymbolEntry {
            kind: ObjectKind::Codeunit,
            namespace: ns.into(),
            package: ns.into(),
            name: r#"Print. "Slip""#.into(),
            id,
            ..Default::default()
        };
        ws.symbols.add_entries(&[
            device(50112, "Dispatch.Live"),
            device(50113, "Dispatch.Draft"),
        ]);
        let text = format!(
            r#"namespace {namespace};
{imports}
codeunit 50111 Queue
{{
    local procedure PrintLocal(var Device: Codeunit "Print. ""Slip""") begin end;
    local procedure PrintFull(Device: Codeunit Dispatch.Live."Print. ""Slip""") begin end;
    local procedure Route(Device: Codeunit Dispatch.Live."Print. ""Slip"""; Ready: Boolean) begin end;
    local procedure Route(Device: Codeunit Dispatch.Draft."Print. ""Slip"""; Due: Date) begin end;
    procedure Submit()
    var
        "Local.Printer": Codeunit "Print. ""Slip""";
        FullPrinter: Codeunit Dispatch.Live."Print. ""Slip""";
        DraftPrinter: Codeunit Dispatch.Draft."Print. ""Slip""";
        Literal: Codeunit "Dispatch.Live.Print. ""Slip""";
        Other: Codeunit "Print";
        Ready: Boolean;
        Tomorrow: Date;
    begin
        {call};
    end;
}}"#
        );
        complete_source(&ws, &text)
    }

    #[test]
    fn object_aliases_use_imports_for_assignments_and_value_and_var_arguments() {
        for call in [
            "PrintLocal(|)",
            "PrintFull(|)",
            r#""Local.Printer" := |"#,
            "FullPrinter := |",
        ] {
            let choices = printer_calls("Dispatch.Tasks", "using dispatch.Live;", call);
            assert_eq!(labels(&choices), ["FullPrinter", "Local.Printer"], "{call}");
        }
        let literal = printer_calls("Dispatch.Tasks", "using Dispatch.Live;", "Literal := |");
        assert_eq!(labels(&literal), ["Literal"]);
    }

    #[test]
    fn object_aliases_prefer_the_current_namespace_and_refuse_ambiguous_imports() {
        for (ns, imports, expected) in [
            (
                "Dispatch.Live",
                "using Dispatch.Draft;",
                Some("FullPrinter"),
            ),
            (
                "Dispatch.Tasks",
                "using Dispatch.Draft;",
                Some("DraftPrinter"),
            ),
            (
                "Dispatch.Tasks",
                "using Dispatch.Live; using Dispatch.Draft;",
                None,
            ),
            ("Dispatch.Tasks", "", None),
        ] {
            let menu = printer_calls(ns, imports, "PrintLocal(|)");
            let mut wanted: Vec<_> = expected.into_iter().chain(["Local.Printer"]).collect();
            wanted.sort_unstable();
            assert_eq!(labels(&menu), wanted, "{ns} {imports}");
        }
    }

    #[test]
    fn object_aliases_bind_an_earlier_argument_to_the_right_overload() {
        let menu = printer_calls(
            "Dispatch.Tasks",
            "using Dispatch.Live;",
            r#"Route("Local.Printer", |)"#,
        );
        let values = labels(&menu);
        assert!(
            values.contains(&"Ready") && values.contains(&"true") && !values.contains(&"Tomorrow"),
            "{values:?}"
        );
    }

    #[test]
    fn object_aliases_also_resolve_live_workspace_objects() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            "/test/Print.al".into(),
            "namespace Example.Tools; codeunit 50101 Printer { }".into(),
        );
        let items = complete_with_variables(
            &ws,
            "UsePrinter(|)",
            "local procedure UsePrinter(var Device: Codeunit Example.Tools.Printer) begin end;",
            "ShortName: Codeunit Printer; OtherName: Codeunit Archive.Printer;",
        );
        assert_eq!(labels(&items), ["ShortName"]);
    }

    #[test]
    fn qualified_variable_arguments_match_the_declared_object() {
        let ws = Workspace::new();
        let variables = r#"LivePrinter: Codeunit Dispatch.Live."Print. ""Slip""";
            DraftPrinter: Codeunit Dispatch.Draft."Print. ""Slip""";
            Other: Codeunit "Dispatch.Live.Print";
            Simple: Codeunit Dispatch.Live.Print;
            Short: Codeunit "Send. ""Slip""";"#;
        for (ty, name) in [
            (r#"Dispatch.Live."Print. ""Slip""""#, "LivePrinter"),
            (r#"Dispatch.Draft."Print. ""Slip""""#, "DraftPrinter"),
            (r#""Dispatch.Live.Print""#, "Other"),
            ("Dispatch.Live.Print", "Simple"),
            (r#""Send. ""Slip""""#, "Short"),
        ] {
            for prefix in ["", "var "] {
                let declarations = format!(
                    "local procedure SelectPrinter({prefix}Device: Codeunit {ty}) begin end;"
                );
                let items =
                    complete_with_variables(&ws, "SelectPrinter(|)", &declarations, variables);
                assert_eq!(labels(&items), [name], "{declarations}");
            }
        }
    }

    #[test]
    fn qualified_variable_in_the_first_argument_narrows_the_next_argument() {
        let ws = Workspace::new();
        let declarations = r#"local procedure SendTo(Device: Codeunit Dispatch.Live."Print Slip"; Check: Boolean) begin end;
            local procedure SendTo(Device: Codeunit Dispatch.Draft."Print Slip"; WhenDue: Date) begin end;"#;
        let variables = r#"Printer: Codeunit Dispatch.Live."Print Slip";"#;
        let items = complete_with_variables(&ws, "SendTo(Printer, |)", declarations, variables);
        assert_eq!(labels(&items), ["Enabled", "false", "true"]);
    }

    #[test]
    fn empty_parentheses_keep_only_methods_without_required_arguments() {
        let ws = Workspace::new();
        let declarations = r#"local procedure QuoteDate(Basis: Date): Date begin exit(Basis); end;
            local procedure QuoteDate(): Date begin exit(Today()); end;
            local procedure "Ship (Before)"(): Date begin exit(Today()); end;
            local procedure "Carrier's (Due)"(Basis: Date): Date begin exit(Basis); end;
            local procedure Estimate(Basis: Date): Date begin exit(Basis); end;"#;
        for call in [
            "PickDate(Qu|oteDate())",
            "Due := this.|()",
            "Due := this.Qu|oteDate(/* keep */)",
        ] {
            let items = complete_indexed(&ws, call, declarations);
            let names = labels(&items);
            for name in ["NextDue", "QuoteDate", "Ship (Before)"] {
                assert!(names.contains(&name), "{call} missing {name} in {names:?}");
            }
            for name in ["Estimate", "Carrier's (Due)", "CalcDate", "DT2Date"] {
                assert!(!names.contains(&name), "{call} included {name}");
            }
            let chosen = items.iter().find(|item| item.label == "QuoteDate").unwrap();
            assert_eq!(chosen.detail.as_deref(), Some("(): Date"), "{call}");
        }
        for call in [
            "this.|",
            "PickDate(|)",
            "Due := this.|",
            "PickDate(this.|(Due))",
            "PickDate(this.E|stimate(Due))",
        ] {
            let items = complete_indexed(&ws, call, declarations);
            assert!(labels(&items).contains(&"Estimate"), "{call}");
        }
    }

    #[test]
    fn replacing_a_callee_checks_the_surviving_arguments_and_the_return_type() {
        let ws = Workspace::new();
        let declarations = r#"local procedure Schedule(AtTime: Time): Date begin exit(Today()); end;
            local procedure Schedule(Basis: Date): Date begin exit(Basis); end;
            local procedure Estimate(Basis: Date): Date begin exit(Basis); end;
            local procedure Edit(var Basis: Date): Date begin exit(Basis); end;
            local procedure Book(First: Date; Last: Date): Date begin exit(First); end;
            local procedure IsReady(Basis: Date): Boolean begin exit(true); end;
            local procedure Apply(Flag: Boolean): Date begin exit(Today()); end;"#;
        for (call, writable) in [
            ("PickDate(|(Due))", true),
            ("PickDate(this.|(Due))", true),
            ("PickDate(this.Sch|edule(/*keep, )*/ Due + 1))", false),
            ("Due := Es|timate(Due)", true),
            ("Due := this.Es|timate(NextDue())", false),
            ("Due := Sch|edule(NextDue() + 1)", false),
        ] {
            let items = complete_indexed(&ws, call, declarations);
            let names = labels(&items);
            for name in ["Estimate", "Schedule"] {
                assert!(names.contains(&name), "{call} missing {name} in {names:?}");
            }
            for name in [
                "NextDue", "Book", "IsReady", "Apply", "Due", "Today", "DMY2Date",
            ] {
                assert!(
                    !names.contains(&name),
                    "{call} included {name} in {names:?}"
                );
            }
            assert_eq!(names.contains(&"Edit"), writable, "{call} {names:?}");
            let chosen = items.iter().find(|item| item.label == "Schedule").unwrap();
            assert_eq!(
                chosen.detail.as_deref(),
                Some("(Basis: Date): Date"),
                "{call}"
            );
        }
        let two = complete_with(&ws, "PickDate(Bo|ok(Due, NextDue()))", declarations);
        assert!(labels(&two).contains(&"Book"));
        assert!(!labels(&two).contains(&"Schedule"));
        let three = complete_with(&ws, "Due := DM|Y2Date(1, 2, 2026)", declarations);
        assert!(labels(&three).contains(&"DMY2Date"), "{:?}", labels(&three));
        assert!(!labels(&three).contains(&"Book"));
    }

    #[test]
    fn boolean_parameters_offer_typed_values_and_var_requires_storage() {
        let ws = Workspace::new();
        assert_eq!(
            labels(&complete(&ws, "SetFlag(|)")),
            ["Enabled", "false", "true"]
        );
        assert_eq!(labels(&complete(&ws, "ReadFlag(|)")), ["Enabled"]);
        assert!(labels(&complete(&ws, "Send(|)")).contains(&"Amount"));
        assert!(labels(&complete(&ws, "SetFlag(Amount > |)")).contains(&"Amount"));
    }

    #[test]
    fn typed_calls_use_the_native_conversion_rules_and_limit_var_to_storage() {
        let ws = Workspace::new();
        let dates = complete(&ws, "PickDate(|)");
        let dates = labels(&dates);
        for date in ["Today", "Due", "WorkDate", "NextDue"] {
            assert!(dates.contains(&date), "{date} in {dates:?}");
        }
        for other in [
            "Message", "Amount", "ClearAll", "Enabled", "true", "PickDate",
        ] {
            assert!(!dates.contains(&other), "{other} in {dates:?}");
        }
        assert_eq!(labels(&complete(&ws, "WriteDate(|)")), ["Due"]);
        assert_eq!(labels(&complete(&ws, "WriteCode(|)")), ["ShipCode"]);
        assert_eq!(
            labels(&complete(&ws, "ChangeNumber(|)")),
            ["Amount", "BigQty"]
        );
        assert_eq!(
            labels(&complete(&ws, "PickCustomer(|)")),
            ["Cust", "TempCust"]
        );
        for expr in ["PickText(|)", "CaptionText := |"] {
            let values = complete(&ws, expr);
            let names = labels(&values);
            for text in [
                "CaptionText",
                "DescriptionLabel",
                "ShipCode",
                "Format",
                "UserId",
            ] {
                assert!(names.contains(&text), "{expr}: {text} in {names:?}");
            }
            assert!(
                !names.contains(&"Message") && !names.contains(&"Amount"),
                "{expr}"
            );
        }
        for expr in ["PickNumber(|)", "Amount := |"] {
            let values = complete(&ws, expr);
            let names = labels(&values);
            for number in ["Amount", "Price", "BigQty"] {
                assert!(names.contains(&number), "{expr}: {number} in {names:?}");
            }
            assert!(
                !names.contains(&"Enabled") && !names.contains(&"true"),
                "{expr}"
            );
        }
    }

    #[test]
    fn overloads_keep_the_union_of_applicable_value_types() {
        let ws = Workspace::new();
        let values = complete(&ws, "Send(|)");
        let names = labels(&values);
        for name in ["true", "false", "Enabled", "Amount"] {
            assert!(names.contains(&name), "{name} in {names:?}");
        }
        for name in ["ClearAll", "Due", "Message", "ShipCode"] {
            assert!(!names.contains(&name), "{name} in {names:?}");
        }
    }

    #[test]
    fn editing_an_earlier_argument_uses_the_rest_of_a_closed_call() {
        let ws = Workspace::new();
        let declarations = r#"
    local procedure Route(Flag: Boolean; Planned: Date) begin end;
    local procedure Route(CountArg: Integer; Title: Text) begin end;
    local procedure Route(Account: Record Customer; Planned: Date; Allowed: Boolean) begin end;"#;
        for (call, expected) in [
            ("Route(|, Due)", "Enabled"),
            ("Route(En|abled, Due + 1)", "Enabled"),
            ("Route(|, NextDue() - /* days */ 2 * Amount)", "Enabled"),
            ("Route(E|, NextDue())", "Enabled"),
            ("Route(Ena|bled, NextDue())", "Enabled"),
            ("Route(|Enabled /* keep */, 'No, thanks')", "Amount"),
            (r#"Route("Gr""|""een", Due)"#, "Enabled"),
            (r#"Route("Gr"|"een", Due)"#, "Enabled"),
            ("Route(Enab|led // keep\n, CaptionText)", "Amount"),
            ("Route(C|ust, Due, true)", "Cust"),
            ("Route(/* 📦 */|, /* handover */ CaptionText)", "Amount"),
            ("Route(|, 'West, East')", "Amount"),
            ("Route(|, Due, true)", "Cust"),
        ] {
            let items = complete_with(&ws, call, declarations);
            let choices: Vec<_> = labels(&items)
                .into_iter()
                .filter(|name| matches!(*name, "Enabled" | "Amount" | "Cust"))
                .collect();
            assert_eq!(choices, [expected], "{call}");
        }
        for call in [
            "Route(|)",
            "Route(|, )",
            "Route(|, , Due)",
            "Route(|, Due",
            "Route(En|abled, , Due)",
            "Route(En|abled, Due",
        ] {
            let items = complete_with(&ws, call, declarations);
            let names = labels(&items);
            for name in ["Enabled", "Amount", "Cust"] {
                assert!(names.contains(&name), "missing {name} in {call}: {names:?}");
            }
        }
    }

    #[test]
    fn temporal_arguments_select_the_same_overload_in_both_declaration_orders() {
        let ws = Workspace::new();
        let date = "local procedure Slot(Flag: Boolean; Planned: Date) begin end;";
        let time = "local procedure Slot(CountArg: Integer; Planned: Time) begin end;";
        let datetime =
            "local procedure Slot(Account: Record Customer; Planned: DateTime) begin end;";
        for order in [[date, time, datetime], [datetime, time, date]] {
            let declarations = order.join("\n");
            for (value, expected) in [
                ("Due + 1", &["Enabled"][..]),
                ("Due + - /* days */ Amount", &["Enabled"][..]),
                ("StartAt + Span", &["Amount"][..]),
                ("StartAt + (/* seconds */ Span)", &["Amount"][..]),
                ("Time", &["Amount"][..]),
                ("TIME()", &["Amount"][..]),
                ("Stamp + (Stamp - Stamp)", &["Cust"][..]),
                ("NextDue() - 2 * Amount", &["Enabled"][..]),
                ("Due + Due", &["Amount", "Cust", "Enabled"][..]),
                ("1 + Due", &["Amount", "Cust", "Enabled"][..]),
                ("Missing + 1", &["Amount", "Cust", "Enabled"][..]),
            ] {
                let items = complete_with_variables(
                    &ws,
                    &format!("Slot(|, {value})"),
                    &declarations,
                    "StartAt: Time; Stamp: DateTime; Span: Duration;",
                );
                let mut names: Vec<_> = labels(&items)
                    .into_iter()
                    .filter(|name| matches!(*name, "Enabled" | "Amount" | "Cust"))
                    .collect();
                names.sort_unstable();
                assert_eq!(names, expected, "{value} with {declarations}");
            }
        }
    }

    #[test]
    fn temporal_keyword_can_be_a_variable_or_a_call() {
        let ws = Workspace::new();
        // System.Time is a static member. Load the same SystemClass as an
        // offline editor. The test above also exercises unqualified Time
        // before the member catalogue is ready.
        let (version, types) = al_semantic::cache::offline_builtins().unwrap();
        al_workspace::set_builtins(&ws, types, &version);
        let overloads = "local procedure Slot(Flag: Boolean; Planned: Date) begin end;
                         local procedure Slot(CountArg: Integer; Planned: Time) begin end;";
        // alc 18 accepts all three spellings. A local named Time hides the
        // implicit call, but Time() still calls the function.
        for (vars, proc, expr, expected) in [
            ("Time: Date;", "", "Time", "Enabled"),
            ("Time: Date;", "", "Time()", "Amount"),
            ("Time: Date;", "", "System.Time", "Amount"),
            (
                "",
                "local procedure Time(): Date begin exit(0D); end;",
                "Time",
                "Enabled",
            ),
            (
                "",
                "local procedure Time(): Date begin exit(0D); end;",
                "Time()",
                "Enabled",
            ),
            (
                "",
                "local procedure Time(): Date begin exit(0D); end;",
                "System.Time()",
                "Amount",
            ),
            ("Integer: Date;", "", "Integer", "Enabled"),
        ] {
            let items = complete_with_variables(
                &ws,
                &format!("Slot(|, {expr})"),
                &format!("{overloads}\n{proc}"),
                vars,
            );
            let names: Vec<_> = labels(&items)
                .into_iter()
                .filter(|name| matches!(*name, "Enabled" | "Amount"))
                .collect();
            assert_eq!(names, [expected], "{vars} {proc} {expr}");
        }
        let items = complete_with_variables(
            &ws,
            "Slot(|, Time)",
            "local procedure Slot(Flag: Boolean; var Planned: Date) begin end;
             local procedure Slot(CountArg: Integer; Planned: Time) begin end;",
            "Time: Date;",
        );
        let names = labels(&items);
        assert!(
            names.contains(&"Enabled") && !names.contains(&"Amount"),
            "{names:?}"
        );
    }

    #[test]
    fn bare_calls_are_not_replaced_by_objects_with_the_same_name() {
        let ws = Workspace::new();
        for (n, name) in ["Today", "NextDue"].iter().enumerate() {
            ws.file_index.add_file(
                format!("/test/{name}.Codeunit.al").into(),
                format!("codeunit {} {name} {{}}", 50110 + n),
            );
        }
        // alc 18 resolves the implicit calls even in a project containing
        // both codeunits. A local variable only wins without parentheses.
        let declarations = "local procedure Route(CountArg: Integer; Planned: Time) begin end;
                            local procedure Route(Flag: Boolean; Planned: Date) begin end;";
        for (vars, expr, expected) in [
            ("", "Today", "Enabled"),
            ("", "NextDue", "Enabled"),
            ("", "Today + 1", "Enabled"),
            ("Today: Time;", "Today", "Amount"),
            ("Today: Time;", "Today()", "Enabled"),
            ("NextDue: Time;", "NextDue", "Amount"),
            ("NextDue: Time;", "NextDue()", "Enabled"),
            ("NextDue: Time;", "this.NextDue()", "Enabled"),
            ("NextDue: Time;", "this.NextDue", "Enabled"),
        ] {
            let items =
                complete_with_variables(&ws, &format!("Route(|, {expr})"), declarations, vars);
            let names: Vec<_> = labels(&items)
                .into_iter()
                .filter(|name| matches!(*name, "Enabled" | "Amount"))
                .collect();
            assert_eq!(names, [expected], "{vars} {expr}");
        }
        // Globals are not methods of this codeunit.
        let items = complete_with(&ws, "Route(|, this.Today())", declarations);
        let names = labels(&items);
        assert!(
            names.contains(&"Enabled") && names.contains(&"Amount"),
            "{names:?}"
        );
    }

    #[test]
    fn unqualified_choices_use_the_nearest_declaration_before_filtering_by_type() {
        let ws = Workspace::new();
        let source = r#"codeunit 50100 Pricing
{
    procedure Collect(DeliveryAllowed: Date; "Delivery Confirmed": Text) DeliveryActive: Date
    var
        DeliveryEnabled: Date;
        DeliveryShown: Boolean;
    begin
        TARGET;
    end;

    local procedure SetFlag(Value: Boolean) begin end;
    local procedure ReadFlag(var Value: Boolean) begin end;
    local procedure PickDate(Value: Date) begin end;

    var
        DeliveryAllowed: Boolean;
        "Delivery Confirmed": Boolean;
        DeliveryActive: Boolean;
        deliveryenabled: Boolean;
        DeliveryShown: Date;
}"#;

        for (edit, expected) in [
            ("SetFlag(Del|)", &["DeliveryShown"][..]),
            ("ReadFlag(|)", &["DeliveryShown"]),
            ("DeliveryShown := Del|", &["DeliveryShown"]),
            (
                "PickDate(Del|)",
                &["DeliveryActive", "DeliveryAllowed", "DeliveryEnabled"],
            ),
        ] {
            // alc binds an unqualified name to the local, parameter or
            // return value even if only the global meets the requested type.
            let items = complete_source(&ws, &source.replace("TARGET", edit));
            let variables = labels(&items)
                .into_iter()
                .filter(|label| label.to_ascii_lowercase().starts_with("delivery"))
                .collect::<Vec<_>>();
            assert_eq!(variables, expected, "{edit}");
        }
    }

    #[test]
    fn a_missing_required_argument_does_not_select_an_outer_overload() {
        let ws = Workspace::new();
        let declarations = "local procedure Route(CountArg: Integer; Size: Integer) begin end;
                            local procedure Route(Flag: Boolean; Planned: Date) begin end;";
        // alc 18 reports AL0126 and AL0135 for these zero-argument
        // calls, both with and without the optional parentheses.
        for (expr, expected) in [
            ("CalcDate", (true, true)),
            ("CalcDate()", (true, true)),
            ("StrLen", (true, true)),
            ("StrLen(/* pending */)", (true, true)),
            ("StrLen('AL')", (true, false)),
            ("StrLen('AL', 'extra')", (true, true)),
            ("Today", (false, true)),
            ("WorkDate()", (false, true)),
        ] {
            let items = complete_with(&ws, &format!("Route(|, {expr})"), declarations);
            let names = labels(&items);
            assert_eq!(
                (names.contains(&"Amount"), names.contains(&"Enabled")),
                expected,
                "{expr} {names:?}"
            );
        }
    }

    #[test]
    fn nested_globals_check_optional_arguments_and_pick_a_unique_return_type() {
        use crate::resolution::test_support::builtin_method;
        let ws = Workspace::new();
        let method = |name, parameter: &str, optional, result| {
            let mut method = builtin_method(name, result);
            method.is_static = true;
            method.parameters.push(al_semantic::MethodParameter {
                name: "Value".into(),
                type_name: parameter.into(),
                is_optional: optional,
                ..Default::default()
            });
            method
        };
        al_workspace::set_builtins(
            &ws,
            vec![al_semantic::BuiltinType {
                name: "SystemClass".into(),
                methods: vec![
                    method("ReadSlot", "Date", true, "Date"),
                    method("ReadSlot", "Integer", false, "Integer"),
                    method("NeedsInput", "Integer", false, "Integer"),
                    method("Ambiguous", "Integer", true, "Integer"),
                    method("Ambiguous", "Date", true, "Date"),
                ],
                enum_values: vec![],
            }],
            "18.0",
        );
        for call in ["PickDate(|)", "Due := |()"] {
            let items = complete(&ws, call);
            assert!(labels(&items).contains(&"ReadSlot"), "{call}");
        }
        let bare = complete(&ws, "Amount := |");
        let empty = complete(&ws, "Amount := |()");
        for name in ["ReadSlot", "NeedsInput"] {
            assert!(labels(&bare).contains(&name), "{name}");
            assert!(!labels(&empty).contains(&name), "{name}()");
        }
        assert!(labels(&bare).contains(&"Ambiguous"));
        assert!(labels(&empty).contains(&"Ambiguous"));
        let declarations = "local procedure Route(CountArg: Integer; Size: Integer) begin end;
                            local procedure Route(Flag: Boolean; Planned: Date) begin end;";
        for (expr, expected) in [
            ("ReadSlot", (false, true)),
            ("ReadSlot()", (false, true)),
            ("ReadSlot(Amount)", (true, false)),
            ("ReadSlot(Due)", (false, true)),
            ("ReadSlot(Missing)", (true, true)),
            ("NeedsInput()", (true, true)),
            ("NeedsInput(1)", (true, false)),
            ("Ambiguous", (true, true)),
        ] {
            let items = complete_with(&ws, &format!("Route(|, {expr})"), declarations);
            let names = labels(&items);
            assert_eq!(
                (names.contains(&"Amount"), names.contains(&"Enabled")),
                expected,
                "{expr} {names:?}"
            );
        }
    }

    #[test]
    fn array_arguments_check_rank_and_element_type_and_require_storage_for_var() {
        let ws = Workspace::new();
        let declarations = r#"
    local procedure ReadParts(Values: array[2] of Text) begin end;
    local procedure ChangeParts(var Values: array[2] of Text[10]) begin end;
    local procedure CheckFlags(Values: array[2] of Boolean) begin end;
    local procedure CheckRecords(Values: array[2] of Record Customer) begin end;
    local procedure GetParts(): array[4] of Text
    var
        Values: array[4] of Text;
    begin
        exit(Values);
    end;"#;
        let vars = r#"
        Parts: array[3] of Text[20];
        Codes: array[2] of Code[10];
        Matrix: array[2, 3] of Text;
        Flags: array[3] of Boolean;
        Buyers: array[3] of Record Customer;
        Products: array[3] of Record Item;"#;
        for (call, expected) in [
            ("ReadParts(|)", &["GetParts", "Parts"][..]),
            ("ChangeParts(|)", &["Parts"]),
            ("CheckFlags(|)", &["Flags"]),
            ("CheckRecords(|)", &["Buyers"]),
        ] {
            let items = complete_with_variables(&ws, call, declarations, vars);
            assert_eq!(labels(&items), expected, "{call}");
        }
    }

    #[test]
    fn an_indexed_element_and_its_array_choose_different_overloads() {
        let ws = Workspace::new();
        let declarations = r#"
    local procedure Store(Part: Text; Planned: Date) begin end;
    local procedure Store(Parts: array[2] of Text; AllParts: Boolean) begin end;"#;
        for (call, wanted, hidden) in [
            ("Store(Parts, |)", "Enabled", "Due"),
            ("Store(Parts[1], |)", "Due", "Enabled"),
        ] {
            let items =
                complete_with_variables(&ws, call, declarations, "Parts: array[4] of Text;");
            let names = labels(&items);
            assert!(
                names.contains(&wanted) && !names.contains(&hidden),
                "{call}: {names:?}"
            );
        }
    }

    #[test]
    fn prior_arguments_narrow_overloads_while_editing_the_next_argument() {
        let ws = Workspace::new();
        let declarations = r#"
    local procedure Route(Flag: Boolean; DueDate: Date) begin end;
    local procedure Route(CustomerArg: Record Customer; Allowed: Boolean) begin end;
    local procedure GetUser(Region: Text): Record Customer
    var
        CustomerRec: Record Customer;
    begin
        exit(CustomerRec);
    end;
    local procedure Deliver(Region: Text; Flag: Boolean; DueDate: Date) begin end;
    local procedure Deliver(Region: Text; CustomerArg: Record Customer; Allowed: Boolean) begin end;"#;
        for call in [
            "Route(Cust, |)",
            "Route(TempCust, E|)",
            "Route(/* , */ Cust /* 😀 */, // remark\r\n             |)",
            "Route(GetUser('a, b'), /* now */ |)",
            "Deliver('a,b', Cust, |)",
            "Route(Cust, |Due)",
        ] {
            let result = complete_with(&ws, call, declarations);
            assert_eq!(labels(&result), ["Enabled", "false", "true"], "{call}");
        }
        for call in [
            "Route(Enabled, |)",
            "Route(false, |)",
            "Route(Price > 0, |)",
            "Route(not Enabled, |)",
            "Deliver('a,b', true, D|)",
        ] {
            let result = complete_with(&ws, call, declarations);
            let names = labels(&result);
            assert!(
                names.contains(&"Due") && names.contains(&"Today"),
                "{call}: {names:?}"
            );
            assert!(
                !names.contains(&"true") && !names.contains(&"Enabled"),
                "{call}: {names:?}"
            );
        }
        // No guess when the evidence is incomplete or the previous
        // argument is itself being corrected. Both sets remain usable.
        for call in ["Route(MissingName, |)", "Route(, |)", "Route(42, |)"] {
            let result = complete_with(&ws, call, declarations);
            let names = labels(&result);
            assert!(
                names.contains(&"true") && names.contains(&"Due"),
                "{call}: {names:?}"
            );
            assert!(!names.contains(&"Amount"), "{call}: {names:?}");
        }
    }

    #[test]
    fn prior_object_enum_and_collection_arguments_exclude_incompatible_overloads() {
        let ws = Workspace::new();
        let declarations = r#"
    local procedure Deliver(Who: Record Customer; Allow: Boolean) begin end;
    local procedure Deliver(Product: Record Item; WhenDue: Date) begin end;
    local procedure Stage(FirstStage: Enum "Test Status"; Allow: Boolean) begin end;
    local procedure Stage(SecondStage: Enum "Ship Status"; WhenDue: Date) begin end;
    local procedure CheckJson(var Obj: JsonObject; Allow: Boolean) begin end;
    local procedure CheckJson(var Token: JsonToken; WhenDue: Date) begin end;
    local procedure CheckList(Numbers: List of [Integer]; Allow: Boolean) begin end;
    local procedure CheckList(Dates: List of [Date]; WhenDue: Date) begin end;"#;
        let variables = r#"
        StatusB: Enum "Ship Status";
        Data: JsonObject;
        Token: JsonToken;
        Numbers: List of [Integer];
        Dates: List of [Date];"#;
        for (call, boolean) in [
            ("Deliver(Cust, |)", true),
            ("Deliver(TempCust, |)", true),
            ("Deliver(Inventory, |)", false),
            ("Stage(State, |)", true),
            ("Stage(StatusB, |)", false),
            ("Stage(StatusB::Ready, |)", false),
            (r#"Stage(Enum::"Ship Status"::Ready, |)"#, false),
            ("CheckJson(Data, |)", true),
            ("CheckJson(Token, |)", false),
            ("CheckList(Numbers, |)", true),
            ("CheckList(Dates, |)", false),
        ] {
            let result = complete_with_variables(&ws, call, declarations, variables);
            let choices = labels(&result);
            assert_eq!(choices.contains(&"Enabled"), boolean, "{call}: {choices:?}");
            assert_eq!(choices.contains(&"Due"), !boolean, "{call}: {choices:?}");
        }
    }

    #[test]
    fn enum_conversion_is_opt_in_on_the_target_and_never_by_reference() {
        let ws = Workspace::new();
        let declarations = r#"
    local procedure Convert(Value: Enum "Test Status"; Allow: Boolean) begin end;
    local procedure Convert(Value: Enum "Legacy Status"; WhenDue: Date) begin end;
    local procedure Edit(var Value: Enum "Test Status"; Allow: Boolean) begin end;
    local procedure Edit(var Value: Enum "Legacy Status"; WhenDue: Date) begin end;"#;
        for enabled in [false, true, false] {
            ws.file_index.add_file("/test/legacy.al".into(), format!(
                r#"enum 50103 "Legacy Status" {{ AssignmentCompatibility = {enabled}; value(1; Ready) {{ }} }}"#
            ));
            for call in ["Convert(State, |)", "Edit(State, |)"] {
                let items = complete_with(&ws, call, declarations);
                let choices = labels(&items);
                assert!(choices.contains(&"Enabled"), "{call}: {choices:?}");
                assert_eq!(
                    choices.contains(&"Due"),
                    enabled && call.starts_with("Convert"),
                    "{call}: {choices:?}"
                );
            }
        }
    }

    #[test]
    fn unfinished_call_before_end_keeps_later_declarations_in_scope() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/unfinished.al").unwrap();
        for call in [
            "CheckFlag(|",
            "Route(Cust, |",
            "Route(Cust, /* 😀 */ | // finish this argument",
            "Route(Cust, |);",
        ] {
            let text = format!(
                r#"codeunit 50110 Delivery
{{
    procedure Verify()
    var
        Cust: Record Customer;
        Allowed: Boolean;
        Due: Date;
    begin
        {call}
    end;

    local procedure Route(Flag: Boolean; WhenDue: Date) begin end;
#if DELIVERY
    local procedure Route(Recipient: Record Customer; Ready: Boolean) begin end;
    local procedure CheckFlag(Ready: Boolean) begin end;
#else
    local procedure Route(Recipient: Record Customer; WhenDue: Date) begin end;
    local procedure CheckFlag(WhenDue: Date) begin end;
#endif
}}"#
            );
            let (prefix, _) = text.split_once('|').unwrap();
            let position = Position {
                line: prefix.matches('\n').count() as u32,
                character: prefix.rsplit('\n').next().unwrap().encode_utf16().count() as u32,
            };
            let source = text.replace('|', "");
            ws.documents
                .replace_or_open(uri.clone(), source.clone())
                .unwrap();
            ws.documents
                .set_preprocessor_symbols(&uri, vec!["DELIVERY".to_owned()].into());
            let result = completions_native(&ws, &uri, position).unwrap();
            assert_eq!(labels(&result), ["Allowed", "false", "true"], "{call}");
            let help = signature::signature_help(&ws, &uri, position)
                .unwrap()
                .unwrap();
            let selected = help.active_signature.unwrap_or(0) as usize;
            assert!(
                help.signatures[selected].label.contains("Ready: Boolean"),
                "{call}"
            );
            assert_eq!(
                ws.documents.get_text(&uri).as_deref(),
                Some(source.as_str())
            );
        }
    }

    #[test]
    fn a_literal_cannot_select_an_overload_that_needs_a_writable_first_argument() {
        let ws = Workspace::new();
        let declarations = r#"
    local procedure Plan(var Flag: Boolean; DueDate: Date) begin end;
    local procedure Plan(Flag: Boolean; Ready: Boolean) begin end;"#;
        for call in ["Plan(true, |)", "Plan(Amount > 0, |)"] {
            let result = complete_with(&ws, call, declarations);
            assert_eq!(labels(&result), ["Enabled", "false", "true"], "{call}");
        }
        let result = complete_with(&ws, "Plan(Enabled, |)", declarations);
        let names = labels(&result);
        assert!(
            names.contains(&"Due") && names.contains(&"true"),
            "{names:?}"
        );
    }

    fn member_workspace() -> Workspace {
        use crate::resolution::test_support::{field, table_entry, workspace_with};
        let mut table = table_entry(
            18,
            "Customer",
            vec![
                field(1, "On Hold", "Boolean"),
                field(2, "Due Day", "Date"),
                field(3, "Units", "Integer"),
                field(4, "Title", "Code[20]"),
                field(5, "Image", "Media"),
            ],
        );
        for (name, result) in [
            ("IsLate", Some("Boolean")),
            ("Refresh", None),
            ("RecordId", Some("RecordId")),
            ("DueDate", Some("Date")),
            ("ReadyStates", Some("array[4] of Boolean")),
            ("ReadyGrid", Some("array[2,3] of Boolean")),
            ("Titles", Some("array[3] of Text")),
        ] {
            table.methods.push(al_symbols::MethodSymbol {
                name: name.into(),
                parameters: vec![],
                return_type: result.map(str::to_owned),
                attributes: vec![],
                is_local: false,
                is_internal: false,
                is_protected: false,
            });
        }
        workspace_with(vec![table])
    }

    #[test]
    fn optional_call_parentheses_do_not_make_a_method_result_writable() {
        let ws = member_workspace();
        // The table fixture supplies IsLate. IsEmpty and GuiAllowed come
        // from the editor's offline Record and System method catalogues.
        let (version, types) = al_semantic::cache::offline_builtins().unwrap();
        al_workspace::set_builtins(&ws, types, &version);
        let declarations = r#"
    local procedure CanPost(): Boolean begin exit(true); end;
    local procedure Plan(var Flag: Boolean; DueDate: Date) begin end;
    local procedure Plan(Flag: Boolean; Ready: Boolean) begin end;
    local procedure Pick(DueDate: Date; var Flag: Boolean) begin end;
    local procedure Pick(Ready: Boolean; Flag: Boolean) begin end;"#;
        // Check both sides of the caret. A writable source leaves both
        // overloads available. A function result rules out the Date choice.
        for (expression, writable) in [
            ("this.CanPost", false),
            ("this. /* comment */ CanPost", false),
            ("this.CanPost()", false),
            ("Cust.IsLate", false),
            ("Cust.IsLate()", false),
            ("Cust.IsEmpty", false),
            ("System.GuiAllowed", false),
            ("(Enabled)", false),
            ("not Enabled", false),
            ("Enabled", true),
            ("Flags[1]", true),
            (r#"Cust."On Hold""#, true),
        ] {
            for call in [
                format!("Plan({expression}, |)"),
                format!("Pick(|, {expression})"),
            ] {
                let items = complete_with_variables(
                    &ws,
                    &call,
                    declarations,
                    "Flags: array[2] of Boolean;",
                );
                let names = labels(&items);
                assert!(names.contains(&"Enabled"), "{call}: {names:?}");
                assert_eq!(names.contains(&"Due"), writable, "{call}: {names:?}");
            }
        }
    }

    #[test]
    fn codeunit_and_interface_results_match_the_argument_even_before_existing_parentheses() {
        use crate::resolution::test_support::workspace_with;
        use al_symbols::{MethodSymbol, ObjectKind, SymbolEntry};

        for (kind, ty) in [
            (ObjectKind::Codeunit, "Codeunit"),
            (ObjectKind::Interface, "Interface"),
        ] {
            let methods = [
                ("Ready", None, Some("Boolean")),
                ("Ready", Some("Integer"), Some("Boolean")),
                ("Due", None, Some("Date")),
                ("SendNow", None, None),
            ]
            .into_iter()
            .map(|(name, parameter, result)| MethodSymbol {
                name: name.into(),
                parameters: parameter
                    .into_iter()
                    .map(|ty: &str| al_symbols::ParameterSymbol {
                        name: "Quantity".into(),
                        type_name: ty.into(),
                        is_var: false,
                    })
                    .collect(),
                return_type: result.map(str::to_owned),
                attributes: vec![],
                is_local: false,
                is_internal: false,
                is_protected: false,
            })
            .collect();
            let ws = workspace_with(vec![SymbolEntry {
                kind,
                id: 50101,
                name: "Routing".into(),
                methods,
                ..Default::default()
            }]);
            let variables = format!("Provider: {ty} Routing;");
            for (call, expected) in [
                ("SetFlag(Provider.|)", vec!["Ready"]),
                ("SetFlag(Provider.R|())", vec!["Ready"]),
                ("SetFlag(Provider.R|eady())", vec!["Ready"]),
                (
                    "SetFlag(Provider.|Due /* existing list */ ())",
                    vec!["Ready"],
                ),
                (r#"SetFlag(Provider."D|ue"())"#, vec!["Ready"]),
                (r#"SetFlag(Provider.|"Due"())"#, vec!["Ready"]),
                (r#"Due := Provider."Rea|dy"()"#, vec!["Due"]),
                ("SetFlag(Provider.| /* () */ ( // note\n ))", vec!["Ready"]),
                ("ReadFlag(Provider.|)", vec![]),
                ("Due := Provider.|", vec!["Due"]),
                (r#"PickDate(Provider."D|")"#, vec!["Due"]),
                (
                    "SetFlag(Provider.|() = Due)",
                    vec!["Due", "Ready", "SendNow"],
                ),
                ("SetFlag(Provider.|(1))", vec!["Ready"]),
                ("SetFlag(Provider.R|eady(Due))", vec![]),
                ("SetFlag(Provider.|(1, 2))", vec![]),
                ("Unknown(Provider.|)", vec!["Due", "Ready", "SendNow"]),
            ] {
                let items = complete_with_variables(&ws, call, "", &variables);
                let selected: Vec<_> = labels(&items)
                    .into_iter()
                    .filter(|name| matches!(*name, "Due" | "Ready" | "SendNow"))
                    .collect();
                assert_eq!(selected, expected, "{ty} {call}");
            }
        }
    }

    #[test]
    fn record_members_follow_the_whole_value_and_require_storage_for_var() {
        let ws = member_workspace();
        for call in [
            "SetFlag(Cust.|)",
            "SetFlag(not Cust.|)",
            "SetFlag(cUsT.iS|)",
            r#"SetFlag(Cust."On|")"#,
            r#"SetFlag(Cust."On| Hold")"#,
            r#"SetFlag(Cust.|"On Hold")"#,
            r#"SetFlag(Cust.U|nits)"#,
            "Enabled := Cust.|",
            r#"Cust."On Hold" := Cust.|"#,
            r#"Cust.Validate("On Hold", Cust.|)"#,
            "SetFlag(Cust.|",
        ] {
            let items = complete(&ws, call);
            let names = labels(&items);
            assert!(
                names.contains(&"On Hold") && names.contains(&"IsLate"),
                "{call}: {names:?}"
            );
            for bad in [
                "Units", "Due Day", "Title", "DueDate", "Refresh", "RecordId", "Image",
            ] {
                assert!(!names.contains(&bad), "{call}: {bad}");
            }
        }
        assert_eq!(labels(&complete(&ws, "ReadFlag(Cust.|)")), ["On Hold"]);
        let date = complete(&ws, r#"Cust.SetRange("Due Day", Due, Cust.|)"#);
        let names = labels(&date);
        assert!(names.contains(&"Due Day") && names.contains(&"DueDate"));
        assert!(!names.contains(&"On Hold"));
        let any = complete_with(
            &ws,
            "AcceptAny(Cust.|)",
            "local procedure AcceptAny(Value: Variant) begin end;",
        );
        let names = labels(&any);
        assert!(
            names.contains(&"DueDate") && names.contains(&"Units") && !names.contains(&"Refresh")
        );
    }

    #[test]
    fn record_members_keep_array_results_separate_from_scalar_fields() {
        let ws = member_workspace();
        // Leave compiler metadata unloaded. CopyArray and the other global
        // calls below therefore use the editor's startup documentation.
        let declarations = "local procedure Approve(States: array[2] of Boolean) begin end;
                            local procedure Fill(var States: array[2] of Boolean) begin end;
                            local procedure Grid(States: array[3,4] of Boolean) begin end;";
        for (call, expected) in [
            ("Approve(Cust.|)", &["ReadyStates"][..]),
            ("Approve(Cust.Re|)", &["ReadyStates"]),
            ("Fill(Cust.|)", &[]),
            ("Grid(Cust.|)", &["ReadyGrid"]),
            ("CopyArray(Lines, Cust.|, 1)", &["Titles"]),
            ("CopyArray(Cust.|, Lines, 1)", &["Titles"]),
            ("CompressArray(Cust.|)", &["Titles"]),
            ("ArrayLen(Cust.|)", &["ReadyStates", "ReadyGrid", "Titles"]),
        ] {
            let items =
                complete_with_variables(&ws, call, declarations, "Lines: array[2] of Text;");
            let names = labels(&items);
            for member in [
                "ReadyStates",
                "ReadyGrid",
                "Titles",
                "On Hold",
                "IsLate",
                "Title",
            ] {
                assert_eq!(
                    names.contains(&member),
                    expected.contains(&member),
                    "{call}: {member} in {names:?}"
                );
            }
        }
        let scalar = complete(&ws, "SetFlag(Cust.|)");
        let names = labels(&scalar);
        assert!(names.contains(&"IsLate") && names.contains(&"On Hold"));
        assert!(!names.contains(&"ReadyStates") && !names.contains(&"ReadyGrid"));
    }

    #[test]
    fn record_member_overloads_keep_the_union_and_narrow_by_previous_arguments() {
        let ws = member_workspace();
        let items = complete(&ws, "Send(Cust.|)");
        let names = labels(&items);
        assert!(
            names.contains(&"Units") && names.contains(&"IsLate") && !names.contains(&"DueDate")
        );
        let declarations = "local procedure Route(Key: Boolean; var Flag: Boolean) begin end;
                            local procedure Route(Key: Integer; Day: Date) begin end;
                            local procedure Current(): Record Customer begin end;";
        let items = complete_with(&ws, "Route(true, Current().|)", declarations);
        assert_eq!(labels(&items), ["On Hold"]);
        let items = complete_with(&ws, "Route(1, Cust.|)", declarations);
        let names = labels(&items);
        assert!(names.contains(&"DueDate") && !names.contains(&"IsLate"));
    }

    #[test]
    fn record_member_try_functions_have_a_boolean_result() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            "/test/customer.al".into(),
            r#"table 50100 Customer {
            fields { field(1; Ready; Boolean) {} }
            [tRyFunction] procedure TryCheck() begin end;
            procedure Refresh() begin end;
        }"#
            .into(),
        );
        let items = complete(&ws, "SetFlag(Cust.|)");
        let names = labels(&items);
        assert!(
            names.contains(&"TryCheck") && !names.contains(&"Refresh"),
            "{names:?}"
        );
        for call in ["PickDate(Cust.|)", "ReadFlag(Cust.|)"] {
            assert!(!labels(&complete(&ws, call)).contains(&"TryCheck"));
        }
    }

    #[test]
    fn record_member_validate_on_a_codeunit_takes_a_value() {
        let ws = member_workspace();
        ws.file_index.add_file(
            "/test/worker.al".into(),
            "codeunit 50101 Worker { procedure Validate(Value: Boolean) begin end; }".into(),
        );
        let items = complete_with_variables(
            &ws,
            "Worker.Validate(Cust.|)",
            "",
            "Worker: Codeunit Worker;",
        );
        let names = labels(&items);
        assert!(
            names.contains(&"IsLate") && !names.contains(&"Units"),
            "{names:?}"
        );
    }

    #[test]
    fn record_member_assignment_preserves_qualified_enum_field_types() {
        use crate::resolution::test_support::{
            enum_entry, enum_value, field, table_entry, workspace_with,
        };
        let mut namespaced = enum_entry(50145, "StageKind", vec![enum_value("Draft", 0)]);
        namespaced.namespace = "Warehouse".into();
        let literal = enum_entry(
            50146,
            "Warehouse.StageKind",
            vec![enum_value("Requested", 0)],
        );
        let ws = workspace_with(vec![
            namespaced,
            literal,
            table_entry(
                18,
                "Customer",
                vec![
                    field(1, "Stage", "Enum Warehouse.StageKind"),
                    field(2, "PreviousStage", "Enum Warehouse.StageKind"),
                    field(3, "Other", "Enum Warehouse.OtherKind"),
                    field(4, "LocalStage", r#"Enum "Warehouse.StageKind""#),
                    field(5, "RowCount", "Integer"),
                ],
            ),
        ]);
        let menu = |call: &str| {
            complete_with_variables(
                &ws,
                call,
                "local procedure Take(Mode: Enum Warehouse.StageKind) begin end;",
                r#"Rows: array[2] of Record Customer;
               Current: Enum Warehouse.StageKind;
               Literal: Enum "Warehouse.StageKind";"#,
            )
        };
        for (target, qualified) in [
            ("Cust.Stage", true),
            ("Cust.LocalStage", false),
            ("Rows[1]. /* trace */ Stage", true),
            ("Rows[1].LocalStage", false),
            ("Current", true),
            ("Literal", false),
        ] {
            let call = format!("{target} := Cust.|");
            let items = menu(&call);
            let names = labels(&items);
            assert_eq!(names.contains(&"Stage"), qualified, "{call}");
            assert_eq!(names.contains(&"PreviousStage"), qualified, "{call}");
            assert_eq!(names.contains(&"LocalStage"), !qualified, "{call}");
            assert!(!names.contains(&"Other"), "{call}");
            assert!(!names.contains(&"RowCount"), "{call}");
            assert!(!names.contains(&"SystemRowVersion"), "{call}");
            let (name, insert) = if qualified {
                ("Draft", r#"Enum::Warehouse."StageKind"::Draft"#)
            } else {
                ("Requested", r#"Enum::"Warehouse.StageKind"::Requested"#)
            };
            let items = menu(&format!("{target} := |"));
            let values = items
                .iter()
                .filter(|i| i.kind == CompletionKind::EnumMember)
                .map(|i| (i.label.as_str(), i.insert_text.as_deref()))
                .collect::<Vec<_>>();
            assert_eq!(values, [(name, Some(insert))], "{target}");
            assert_eq!(labels(&items).contains(&"Current"), qualified, "{target}");
            assert_eq!(labels(&items).contains(&"Literal"), !qualified, "{target}");
            assert_eq!(
                labels(&menu(&format!("Message('%1', {target}::|)"))),
                [name],
                "{target}"
            );
        }
        for expr in [
            "Enum::Warehouse.StageKind",
            "Warehouse.StageKind",
            r#"Enum::Warehouse."StageKind""#,
        ] {
            assert_eq!(
                labels(&menu(&format!("Take({expr}::|)"))),
                ["Draft"],
                "{expr}"
            );
        }
        assert_eq!(
            labels(&menu(r#"Take(Enum::"Warehouse.StageKind"::|)"#)),
            ["Requested"]
        );
        let items = menu("Take(Cust.|)");
        assert!(labels(&items).contains(&"Stage"));
        assert!(!labels(&items).contains(&"SystemRowVersion"));
    }

    #[test]
    fn numeric_menus_avoid_suggesting_implicit_enum_conversions() {
        use crate::resolution::test_support::{field, table_entry, workspace_with};
        let ws = workspace_with(vec![table_entry(
            18,
            "Customer",
            vec![
                field(1, "Stage", r#"Enum "Test Status""#),
                field(2, "Quantity", "Integer"),
            ],
        )]);
        let declarations = r#"local procedure TakeCount(Value: Integer) begin end;
            local procedure ReadStage(): Enum "Test Status" begin end;"#;
        for call in [
            "TakeCount(Cust.|)",
            "BigQty := Cust.|",
            "TakeCount(|)",
            "Amount := |",
        ] {
            let items = complete_with(&ws, call, declarations);
            let names = labels(&items);
            let expected = if call.contains("Cust.") {
                "Quantity"
            } else {
                "Amount"
            };
            assert!(names.contains(&expected), "{call} {names:?}");
            for invalid in ["Stage", "State", "ReadStage"] {
                assert!(!names.contains(&invalid), "{call} {names:?}");
            }
        }
        let ordinary = complete_with(&ws, "Cust.|", declarations);
        assert!(labels(&ordinary).contains(&"Stage"));
    }

    #[test]
    fn record_member_enum_conversions_follow_the_destination_and_var() {
        use crate::resolution::test_support::{field, table_entry, workspace_with};
        let ws = workspace_with(vec![table_entry(
            18,
            "Customer",
            vec![
                field(1, "Stage", r#"Enum "Order Status""#),
                field(2, "Other", r#"Enum "Ship Status""#),
            ],
        )]);
        let declarations = r#"local procedure Edit(var Status: Enum "Order Status") begin end;
            local procedure Take(Status: Enum "Order Status") begin end;"#;
        for enabled in [false, true] {
            ws.file_index.add_file("/test/status.al".into(), format!(
                r#"enum 50102 "Order Status" {{ AssignmentCompatibility = {enabled}; value(0; Ready) {{}} }}"#
            ));
            for call in ["Take(Cust.|)", "Edit(Cust.|)"] {
                let items = complete_with(&ws, call, declarations);
                let names = labels(&items);
                assert!(names.contains(&"Stage"));
                assert_eq!(
                    names.contains(&"Other"),
                    enabled && call.starts_with("Take"),
                    "{call}"
                );
            }
        }
    }

    #[test]
    fn record_member_operands_and_unknown_calls_keep_the_ordinary_menu() {
        let ws = member_workspace();
        let all = complete(&ws, "Cust.|");
        assert!(labels(&all).contains(&"Refresh"));
        for call in [
            "SetFlag(Cust.| > 0)",
            "SetFlag(Cust.U| /* next */ <> 0)",
            "SetFlag(Cust.U|nits /* next */ <> 0)",
            r#"SetFlag(Cust."Due| Day" <> Due)"#,
            "SetFlag((Cust.|) > Amount)",
            "SetFlag(Cust.|.StartsWith('A'))",
            "SetFlag(Enabled and Cust.| > 0)",
            "SetFlag(Unknown(Cust.|))",
            "Enabled := Cust.| = Due",
            "Enabled := Amount < Cust.|",
        ] {
            assert_eq!(labels(&complete(&ws, call)), labels(&all), "{call}");
        }
    }

    #[test]
    fn qualified_field_arguments_keep_only_the_calling_records_fields() {
        let ws = member_workspace();
        let fields = complete(&ws, "Cust.Validate(|, Enabled)");
        assert!(labels(&fields).contains(&"On Hold"));
        for call in [
            "Cust.Validate(Cust.|, Enabled)",
            r#"Cust.TestField("cust".|)"#,
            "Cust.SetCurrentKey(Units, Cust.|)",
            "with Cust do SetRange(Cust.|)",
        ] {
            let items = complete(&ws, call);
            assert_eq!(labels(&items), labels(&fields), "{call}");
            assert!(items.iter().all(|i| i.kind == CompletionKind::Field));
        }
        for call in [
            "TempCust.Validate(Cust.|, Enabled)",
            "Cust.SetCurrentKey(Units, TempCust.|)",
            "with Cust do SetRange(TempCust.|)",
        ] {
            assert!(complete(&ws, call).is_empty(), "{call}");
        }
    }

    #[test]
    fn option_field_values_are_scoped_to_the_record_and_field() {
        use crate::resolution::test_support::{field, table_entry};
        let ws = Workspace::new();
        ws.symbols.add_entries(&[
            table_entry(
                18,
                "Customer",
                vec![field(
                    1,
                    "Route Kind",
                    r#"Option " ",Courier,"Post Box","A ""B""""#,
                )],
            ),
            table_entry(
                27,
                "Item",
                vec![field(2, "Route Kind", "Option Default,No,Yes")],
            ),
        ]);
        for call in [
            r#"Cust.Validate("Route Kind", |)"#,
            r#"Cust.TestField(/* key */ "Route Kind" /* , */, |)"#,
            r#"Cust.SetRange("Route Kind", Cust."Route Kind"::Courier, |)"#,
            r#"Cust.ModifyAll("Route Kind", Po|, true)"#,
            r#"Cust.SetFilter("Route Kind", '%1', |)"#,
            r#"Cust."Route Kind" := |"#,
        ] {
            let items = complete(&ws, call);
            assert_eq!(
                labels(&items),
                [" ", "A \"B\"", "Courier", "Post Box"],
                "{call}"
            );
            for item in items {
                assert_eq!(item.kind, CompletionKind::EnumMember);
                assert_eq!(
                    item.insert_text.unwrap(),
                    format!(r#"Cust."Route Kind"::{}"#, quoted_name(&item.label)),
                    "{call}"
                );
            }
        }
        let items = complete(&ws, r#"Inventory.Validate("Route Kind", |)"#);
        assert_eq!(labels(&items), ["Default", "No", "Yes"]);
        let items = complete(&ws, r#"Cust."Route Kind" := Cust."Route Kind"::|"#);
        assert_eq!(labels(&items), [" ", "A \"B\"", "Courier", "Post Box"]);
        let item = items.iter().find(|it| it.label == "Post Box").unwrap();
        assert_eq!(item.insert_text.as_deref(), Some(r#""Post Box""#));
    }

    #[test]
    fn assigning_through_a_chain_and_typing_scope_keep_the_selected_field() {
        use crate::resolution::test_support::{field, table_entry};
        let ws = Workspace::new();
        let (version, types) = al_semantic::cache::offline_builtins().unwrap();
        al_workspace::set_builtins(&ws, types, &version);
        ws.symbols.add_entries(&[table_entry(
            18,
            "Customer",
            vec![
                field(1, "Status", r#"Option Auto,,"In Transit","begin""#),
                field(2, "Blocked", "Boolean"),
            ],
        )]);
        let menu = |expr: &str| {
            let text = format!(
                r#"codeunit 50101 "Route Test" {{
                    local procedure ReadRow(): Record Customer begin exit(RecForTest); end;
                    local procedure Choose(): Integer begin exit(1); end;
                    procedure Check()
                    var
                        Cust: Record Customer;
                        Status: Option LocalOnly,Other;
                        Rows: array[3] of Record Customer;
                        Index: Integer;
                        Enabled: Boolean;
                    begin
                        {expr};
                    end;
                    var RecForTest: Record Customer;
                }}"#
            );
            ws.file_index
                .add_file("/test/calls.al".into(), text.replace('|', ""));
            complete_source(&ws, &text)
        };
        for owner in [
            "Rows[Index]",
            "Rows[Choose()]",
            "ReadRow()",
            "ReadRow",
            "ReadRow /* call */ ()",
            "(Cust)",
            "this.ReadRow()",
        ] {
            let expr = format!("{owner}.Status := |");
            let items = menu(&expr);
            assert_eq!(labels(&items), ["Auto", "In Transit", "begin"], "{expr}");
            for (name, value) in [("Auto", "0"), ("In Transit", "2"), ("begin", "3")] {
                let member = items.iter().find(|i| i.label == name).unwrap();
                assert_eq!(member.insert_text.as_deref(), Some(value), "{expr}");
            }
            for expr in [
                format!("Status := {owner}.Status::|"),
                format!(r#"Message('%1', {owner}.Status::"In|")"#),
                format!("{owner} . /* 🧾 */ Status := |"),
                format!("{owner} .\n            Status := |"),
            ] {
                let items = menu(&expr);
                assert_eq!(labels(&items), ["Auto", "In Transit", "begin"], "{expr}");
                if expr.ends_with("::|") {
                    let member = items.iter().find(|i| i.label == "In Transit").unwrap();
                    assert_eq!(member.insert_text.as_deref(), Some(r#""In Transit""#));
                }
            }
            let expr = format!("{owner}.Blocked := |");
            assert_eq!(labels(&menu(&expr)), ["Enabled", "false", "true"], "{expr}");
            let expr = format!("{owner}.Blocked := Cust.|");
            let items = menu(&expr);
            let names = labels(&items);
            assert!(
                names.contains(&"IsEmpty") && !names.contains(&"DeleteAll"),
                "{expr} {names:?}"
            );
            let fields: Vec<_> = items
                .iter()
                .filter(|i| i.kind == CompletionKind::Field)
                .map(|i| i.label.as_str())
                .collect();
            assert_eq!(fields, ["Blocked"], "{expr}");
        }
        assert_eq!(labels(&menu("Status := Status::|")), ["LocalOnly", "Other"]);
    }

    #[test]
    fn option_field_values_follow_edited_workspace_properties() {
        let ws = Workspace::new();
        let path = std::path::PathBuf::from("/test/Customer.Table.al");
        for (members, expected) in [
            (
                r#"Active, /* not a choice */ "In Transit""#,
                ["Active", "In Transit"],
            ),
            ("Open,Released", ["Open", "Released"]),
        ] {
            ws.file_index.add_file(
                path.clone(),
                format!(
                    r#"table 50100 Customer {{ fields {{
                        field(1; State; Option) {{ OptionMembers = {members}; }}
                        field(2; Other; Option) {{ OptionMembers = Unused,Hidden; }}
                    }} }}"#
                ),
            );
            for call in [
                "Cust.Validate(State, |)",
                "Cust.State := |",
                "Cust.State := Cust.State::|",
            ] {
                assert_eq!(labels(&complete(&ws, call)), expected, "{call}");
            }
        }
    }

    #[test]
    fn option_field_lookup_distinguishes_a_table_a_local_and_an_explicit_with() {
        let ws = Workspace::new();
        let menu = |locals: &str, call: &str| {
            let source = format!(
                r#"table 50100 Customer {{
                    fields {{
                        field(1; Status; Option) {{ OptionMembers = Open,"In Transit"; }}
                        field(2; "Ship. Kind"; Option) {{ OptionMembers = Direct,Delivery; }}
                    }}
                    procedure Check()
                    var Cust: Record Customer; {locals}
                    begin
                        {call};
                    end;
                }}"#
            );
            ws.file_index
                .add_file("/test/calls.al".into(), source.replace('|', ""));
            complete_source(&ws, &source)
        };
        let local = "Status: Option Draft,Published;";
        for (locals, call) in [
            ("", "Status := |"),
            ("", "Status := Status::|"),
            (local, "with Cust do Status := |"),
            (local, "with Cust do Status := Status::|"),
            (local, "Validate(Rec.Status, |)"),
            (local, "Rec.SetRange(Rec.Status, |)"),
        ] {
            let items = menu(locals, call);
            assert_eq!(labels(&items), ["In Transit", "Open"], "{call}");
            if call.contains("Rec.Status") {
                assert!(items.iter().all(|i| i
                    .insert_text
                    .as_deref()
                    .unwrap()
                    .starts_with("Rec.Status::")));
            }
        }
        assert_eq!(
            labels(&menu(local, "Status := Status::|")),
            ["Draft", "Published"]
        );
        assert_eq!(
            labels(&menu(local, r#""Ship. Kind" := |"#)),
            ["Delivery", "Direct"]
        );
    }

    #[test]
    fn with_fields_hide_variables_before_matching_an_argument_or_an_option_owner() {
        let ws = Workspace::new();
        let menu = |locals: bool, call: &str| {
            let vars = "Status: Option Standard,Deferred; Code: Boolean;";
            let (local, global) = if locals { (vars, "") } else { ("", vars) };
            let text = format!(
                r#"table 50102 "Route Plan" {{
                    fields {{
                        field(1; Code; Code[20]) {{ }}
                        field(2; Status; Option) {{ OptionMembers = Auto,"In Transit"; }}
                    }}
                    local procedure Pack(Method: Option Standard,Deferred) begin end;
                    local procedure Enabled(Ok: Boolean) begin end;
                    procedure Check()
                    var Row: Record "Route Plan"; Flag: Boolean; {local}
                    begin
                        {call};
                    end;
                    var Spare: Integer; {global}
                }}"#
            );
            ws.file_index
                .add_file("/test/calls.al".into(), text.replace('|', ""));
            complete_source(&ws, &text)
        };
        for local in [true, false] {
            assert_eq!(
                labels(&menu(local, "Pack(Status::|)")),
                ["Deferred", "Standard"]
            );
            assert_eq!(
                labels(&menu(local, "with Row do Pack(Status::|)")),
                ["Auto", "In Transit"]
            );
            assert_eq!(
                labels(&menu(local, "Pack(Row.Status::|)")),
                ["Auto", "In Transit"]
            );
            let plain = menu(local, "Pack(|)");
            assert!(labels(&plain).contains(&"Status"));
            let scoped = menu(local, "with Row do Pack(|)");
            assert_eq!(labels(&scoped), ["Deferred", "Standard"]);
            assert!(scoped
                .iter()
                .all(|item| matches!(item.insert_text.as_deref(), Some("0" | "1"))));
            for expr in ["Enabled(|)", "Flag := |"] {
                assert!(labels(&menu(local, expr)).contains(&"Code"));
                let filtered = menu(local, &format!("with Row do {expr}"));
                assert_eq!(labels(&filtered), ["Flag", "false", "true"], "{expr}");
            }
        }
    }

    #[test]
    fn implicit_with_hides_a_global_but_preserves_a_local_and_honours_the_pragma() {
        use crate::resolution::test_support::{field, table_entry};
        let ws = Workspace::new();
        ws.symbols.add_entries(&[table_entry(
            18,
            "Customer",
            vec![field(1, "Code", "Code[20]")],
        )]);
        for (pragma, local, visible) in [
            ("enable", "", false),
            ("enable", "var Code: Boolean;", true),
            ("disable", "", true),
        ] {
            let text = format!(
                r#"#pragma implicitwith {pragma}
page 50100 "Customer Card" {{
    SourceTable = Customer;
    local procedure Enabled(Ok: Boolean) begin end;
    procedure Check()
    {local}
    begin
        Enabled(|);
    end;
    var Code: Boolean;
}}"#
            );
            let items = complete_source(&ws, &text);
            assert_eq!(labels(&items).contains(&"Code"), visible, "{text}");
            assert!(labels(&items).contains(&"true"));
        }
    }

    #[test]
    fn only_this_can_reach_globals_and_local_procedures_on_the_same_object() {
        let ws = Workspace::new();
        let (version, types) = al_semantic::cache::offline_builtins().unwrap();
        al_workspace::set_builtins(&ws, types, &version);
        let menu = |call: &str| {
            let text = format!(
                r#"table 50102 "Route Plan" {{
                    fields {{
                        field(1; Code; Code[20]) {{ }}
                        field(2; Status; Option) {{ OptionMembers = Auto,"In Transit"; }}
                    }}
                    local procedure IsPending(): Boolean begin exit(false); end;
                    internal procedure IsInHouse(): Boolean begin exit(true); end;
                    procedure IsAvailable(): Boolean begin exit(true); end;
                    local procedure ReadRow(): Record "Route Plan" begin exit(Rec); end;
                    local procedure Enabled(Ok: Boolean) begin end;
                    procedure Check()
                    var Other: Record "Route Plan"; Flag: Boolean;
                    begin
                        {call};
                    end;
                    var AllowEdit: Boolean; Code: Boolean; Status: Option Standard,Deferred;
                        GlobalPhase: Option First,Second;
                }}"#
            );
            ws.file_index
                .add_file("/test/calls.al".into(), text.replace('|', ""));
            complete_source(&ws, &text)
        };
        // The platform also supplies valid Boolean methods such as IsEmpty.
        let table_values = |expr: &str| {
            let mut items = menu(expr);
            items.retain(|item| {
                item.kind != CompletionKind::Method
                    || !al_syntax::language_data::is_record_method(&item.label)
            });
            items
        };
        for owner in ["Rec", "xRec", "Other", "ReadRow()", "this.ReadRow()"] {
            let menu_items = menu(&format!("{owner}.|"));
            let all = labels(&menu_items);
            for name in ["IsAvailable", "IsInHouse", "Status", "Code"] {
                assert!(all.contains(&name), "{owner} missing {name}");
            }
            for name in ["IsPending", "Enabled", "ReadRow", "AllowEdit"] {
                assert!(!all.contains(&name), "{owner} leaked {name}");
            }
            for expr in [format!("Enabled({owner}.|)"), format!("Flag := {owner}.|")] {
                let values = menu(&expr);
                let names = labels(&values);
                assert!(names.contains(&"IsEmpty"), "{expr}");
                assert!(!names.contains(&"DeleteAll"), "{expr}");
                assert_eq!(
                    labels(&table_values(&expr)),
                    ["IsAvailable", "IsInHouse"],
                    "{expr}"
                );
            }
        }
        for call in ["Enabled(this.|)", "Flag := THIS.|"] {
            assert_eq!(
                labels(&table_values(call)),
                ["AllowEdit", "IsAvailable", "IsInHouse", "IsPending"],
                "{call}"
            );
        }
        let items = menu("this.|");
        // The compiler reports AL0275 when this. names both a global and a field.
        assert!(!labels(&items).contains(&"Code"));
        assert!(!labels(&items).contains(&"Status"));
        assert!(labels(&items).contains(&"Enabled"));

        // A user can type the entire member even when the dot menu hides it.
        for owner in ["Rec", "xRec", "Other", "ReadRow()", "(this)", "(Rec)"] {
            let name = format!("{owner}.GlobalPhase");
            assert!(
                menu(&format!("Message('%1', {name}::|)")).is_empty(),
                "{name}"
            );
            let items = menu(&format!("{name} := |"));
            assert!(items.is_empty(), "{name}");
            assert_eq!(
                labels(&menu(&format!("Message('%1', {owner}.Status::|)"))),
                ["Auto", "In Transit"],
                "{owner}"
            );
        }
        assert!(menu("Message('%1', this.Status::|)").is_empty());
        assert!(menu("this.Status := |").is_empty());
        assert_eq!(
            labels(&menu("Message('%1', this.GlobalPhase::|)")),
            ["First", "Second"]
        );
    }

    #[test]
    fn page_field_values_respect_implicit_with_and_local_shadowing() {
        use crate::resolution::test_support::{enum_entry, enum_value, field, table_entry};
        let ws = Workspace::new();
        let mut unrelated = enum_entry(-1, "Status", vec![enum_value("Canceled", 0)]);
        unrelated.synthetic = true;
        ws.symbols.add_entries(&[
            table_entry(
                18,
                "Customer",
                vec![field(1, "Status", "Option Active,Frozen")],
            ),
            unrelated,
        ]);
        let menu = |pragma, local, call| {
            complete_source(
                &ws,
                &format!(
                    r#"#pragma implicitwith {pragma}
page 50100 "Customer Card" {{
    SourceTable = Customer;
    procedure Check()
    {local}
    begin
        {call};
    end;
}}"#
                ),
            )
        };
        let local = "var Status: Option Draft,Published;";
        let items = menu("enable", local, "Validate(Status, |)");
        assert_eq!(labels(&items), ["Active", "Frozen"]);
        for item in &items {
            assert_eq!(
                item.insert_text.as_deref(),
                Some(format!("Rec.Status::{}", item.label).as_str())
            );
        }
        assert_eq!(
            labels(&menu("enable", local, "Status := Status::|")),
            ["Draft", "Published"]
        );
        assert_eq!(
            labels(&menu("enable", "", "Status := Status::|")),
            ["Active", "Frozen"]
        );
        assert_eq!(
            labels(&menu("disable", "", "Rec.Status := Rec.Status::|")),
            ["Active", "Frozen"]
        );
        assert!(menu("disable", "", "Rec.Status := Status::|").is_empty());
        assert!(menu("disable", "", "Rec.Status := Enum::Status::|").is_empty());
    }

    #[test]
    fn option_fields_beat_a_package_enum_of_the_same_name_in_the_current_record() {
        use crate::resolution::test_support::{enum_entry, enum_value, field, table_entry};
        let ws = Workspace::new();
        ws.symbols.add_entries(&[
            table_entry(
                18,
                "Customer",
                vec![field(1, "Status", "Option Active,Frozen")],
            ),
            enum_entry(
                50100,
                "Status",
                vec![enum_value("Active", 0), enum_value("Other", 1)],
            ),
        ]);
        let items = complete(&ws, "with Cust do Status := |");
        assert_eq!(labels(&items), ["Active", "Frozen"]);
        assert!(items
            .iter()
            .all(|i| i.insert_text.as_deref().unwrap().starts_with("Status::")));
        assert_eq!(
            labels(&complete(&ws, "with Cust do Status := Enum::Status::|")),
            ["Active", "Other"]
        );
    }

    #[test]
    fn options_without_a_safe_qualifier_keep_their_original_ordinals() {
        let ws = Workspace::new();
        let menu = |call| {
            complete_with_variables(
                &ws,
                call,
                r#"local procedure SelectMode(Mode: Option Auto,,"Manual Mode"," ") begin end;
               local procedure EditMode(var Mode: Option Auto,,"Manual Mode"," ") begin end;"#,
                "",
            )
        };
        let items = menu("SelectMode(|)");
        assert_eq!(labels(&items), [" ", "Auto", "Manual Mode"]);
        for (name, value) in [("Auto", "0"), ("Manual Mode", "2"), (" ", "3")] {
            let item = items.iter().find(|i| i.label == name).unwrap();
            assert_eq!(item.insert_text.as_deref(), Some(value));
            assert_eq!(item.detail.as_ref().unwrap(), &format!("Option {value}"));
        }
        assert!(menu("EditMode(|)").is_empty());
    }

    #[test]
    fn option_variables_use_the_destination_members_and_compatible_values() {
        let ws = Workspace::new();
        let complete = |call| {
            complete_with_variables(
                &ws,
                call,
                "",
                r#"Target: Option Red,Blue,"Dark Green";
                   Matching: Option Red,Blue,"Dark Green";
                   Unrelated: Option Active,Inactive;"#,
            )
        };
        let items = complete("Target := |");
        assert_eq!(
            labels(&items),
            ["Blue", "Dark Green", "Matching", "Red", "Target"]
        );
        let item = items.iter().find(|it| it.label == "Dark Green").unwrap();
        assert_eq!(item.insert_text.as_deref(), Some(r#"Target::"Dark Green""#));
        let items = complete("Target := Target::|");
        assert_eq!(labels(&items), ["Blue", "Dark Green", "Red"]);
    }

    #[test]
    fn record_value_parameters_follow_quoted_field_names() {
        use crate::resolution::test_support::{field, table_entry};
        let ws = Workspace::new();
        ws.symbols.add_entries(&[table_entry(
            18,
            "Customer",
            vec![
                field(1, "No.", "Code[20]"),
                field(2, "Prices Including VAT", "Boolean"),
                field(3, "Ship \"Today\"", "Boolean"),
            ],
        )]);
        for call in [
            r#"Cust.Validate("Prices Including VAT", |)"#,
            r#"Cust.Validate(/* field */ "Prices Including VAT" /* , */, |)"#,
            "Cust.Validate(\"Prices Including VAT\", // yes or no\n            |)",
            r#"Cust.TestField("Prices Including VAT", |)"#,
            r#"Cust.SetRange("Ship ""Today""", false, |)"#,
            r#"Cust.ModifyAll("Prices Including VAT", |)"#,
        ] {
            assert_eq!(
                labels(&complete(&ws, call)),
                ["Enabled", "false", "true"],
                "{call}"
            );
        }
        let values = complete(&ws, r#"Cust.SetRange("No.", ShipCode, |)"#);
        let names = labels(&values);
        assert!(names.contains(&"ShipCode") && names.contains(&"CaptionText"));
        assert!(!names.contains(&"Amount") && !names.contains(&"true"));
    }

    #[test]
    fn boolean_assignments_follow_variables_and_fields_but_not_compound_operands() {
        use crate::resolution::test_support::{field, table_entry};
        let ws = Workspace::new();
        ws.symbols.add_entries(&[table_entry(
            18,
            "Customer",
            vec![field(1, "On Hold", "Boolean")],
        )]);
        for expr in [
            "Enabled := |",
            "Enabled := tr|",
            "Enabled :=\n          |",
            "Cust.\"On Hold\" := |",
        ] {
            assert_eq!(
                labels(&complete(&ws, expr)),
                ["Enabled", "false", "true"],
                "{expr}"
            );
        }
        for expr in [
            "Enabled := Amount > |",
            "Enabled := A|mount > 0",
            "SetFlag(A|mount /* next */ > 0)",
            "SetFlag(|Amount > 0)",
            "Amount := |",
            "Unknown := |",
        ] {
            assert!(labels(&complete(&ws, expr)).contains(&"Amount"), "{expr}");
        }
    }

    #[test]
    fn unqualified_system_members_are_not_hidden_by_packages_with_the_same_names() {
        use crate::resolution::test_support::{
            builtin_method, enum_entry, enum_value, field, table_entry,
        };
        let ws = Workspace::new();
        ws.symbols.add_entries(&[
            table_entry(1, "Session", vec![field(1, "User ID", "Text")]),
            enum_entry(2, "Action", vec![enum_value("Post", 0)]),
        ]);
        let mut method = builtin_method("CurrentClientType", "ClientType");
        method.is_static = true;
        al_workspace::set_builtins(
            &ws,
            vec![
                al_semantic::BuiltinType {
                    name: "SessionClass".into(),
                    methods: vec![method],
                    enum_values: vec![],
                },
                al_semantic::BuiltinType {
                    name: "Action".into(),
                    methods: vec![],
                    enum_values: vec!["OK".into(), "Cancel".into()],
                },
            ],
            "test",
        );
        assert_eq!(labels(&complete(&ws, "Session.|")), ["CurrentClientType"]);
        assert_eq!(labels(&complete(&ws, "Action::|")), ["Cancel", "OK"]);
        assert_eq!(labels(&complete(&ws, "\"Action\"::|")), ["Post"]);
    }

    #[test]
    fn reserved_values_keep_their_quotes_when_inserted_after_a_qualifier() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            "/test/status.al".into(),
            r#"enum 50100 "Test Status" { value(0; "begin") { } }"#.into(),
        );
        for (input, expected) in [
            ("Choose(|)", r#"Enum::"Test Status"::"begin""#),
            ("Choose(State::|)", r#""begin""#),
            ("Mode := |", r#"Mode::"begin""#),
            ("Mode := Mode::|", r#""begin""#),
        ] {
            let items = complete_with_variables(&ws, input, "", r#"Mode: Option Auto,"begin";"#);
            let item = items.iter().find(|i| i.label == "begin").unwrap();
            assert_eq!(item.insert_text.as_deref(), Some(expected), "{input}");
        }
    }

    #[test]
    fn enum_arguments_insert_a_qualified_value_or_a_compatible_variable() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            "/test/status.al".into(),
            r#"enum 50100 "Test Status" { value(0; Ready) { } value(1; "On Hold") { } }"#.into(),
        );
        let items = complete(&ws, "Choose(|)");
        assert_eq!(labels(&items), ["On Hold", "Ready", "State"]);
        let held = items.iter().find(|item| item.label == "On Hold").unwrap();
        assert_eq!(
            held.insert_text.as_deref(),
            Some(r#"Enum::"Test Status"::"On Hold""#)
        );
        for input in [
            r#"Choose("On|")"#,
            r#"State := "On|""#,
            r#"State := /* change */ "On|""#,
        ] {
            let items = complete(&ws, input);
            assert_eq!(labels(&items), ["On Hold", "Ready", "State"], "{input}");
            let value = items.iter().find(|item| item.label == "On Hold").unwrap();
            assert_eq!(value.insert_text, held.insert_text);
        }
        for input in [
            r#"Choose(Enum::"Test Status"::|)"#,
            r#"Choose(Enum::"Test Status"::"On|")"#,
            r#"State := State::"On|""#,
        ] {
            let items = complete(&ws, input);
            assert_eq!(labels(&items), ["On Hold", "Ready"], "{input}");
            assert!(items.iter().all(|item| !item
                .insert_text
                .as_deref()
                .unwrap_or_default()
                .contains("::")));
        }
    }

    #[test]
    fn shorter_overload_keeps_repeated_record_field_arguments() {
        use crate::resolution::test_support::{field, table_entry, workspace_with};
        let mut table = table_entry(
            18,
            "Customer",
            vec![
                field(1, "EnD", "Boolean"),
                field(2, "True", "Boolean"),
                field(3, "DueDate", "Date"),
            ],
        );
        table.methods.push(al_symbols::MethodSymbol {
            name: "SetCurrentKey".into(),
            parameters: vec![al_symbols::ParameterSymbol {
                name: "Value".into(),
                type_name: "Boolean".into(),
                is_var: false,
            }],
            return_type: None,
            attributes: vec![],
            is_local: false,
            is_internal: false,
            is_protected: false,
        });
        let ws = workspace_with(vec![table]);
        let (version, types) = al_semantic::cache::offline_builtins().unwrap();
        al_workspace::set_builtins(&ws, types, &version);
        let fields = complete(&ws, "Cust.SetRange(|)");
        let first = complete(&ws, "Cust.SetCurrentKey(|)");
        // The declared Boolean overload still accepts another record's
        // Boolean fields, but it cannot take the two-argument form.
        let other = complete(&ws, "Cust.SetCurrentKey(TempCust.|)");
        let names = labels(&other);
        assert!(names.contains(&"EnD") && names.contains(&"True") && names.contains(&"IsEmpty"));
        assert!(!names.contains(&"DueDate") && !names.contains(&"SetRange"));
        assert!(complete(&ws, "Cust.SetCurrentKey(TempCust.|, EnD)").is_empty());
        let mut expected = labels(&fields);
        expected.extend(["Enabled", "false", "true"]);
        expected.sort_unstable();
        assert_eq!(labels(&first), expected);
        let quoted = first.iter().find(|item| item.label == "True").unwrap();
        assert_eq!(quoted.insert_text.as_deref(), Some("\"True\""));
        let literal = first.iter().find(|item| item.label == "true").unwrap();
        assert_eq!(literal.kind, CompletionKind::Value);
        assert_eq!(literal.insert_text, None);

        let earlier = complete(&ws, "Cust.SetCurrentKey(|, SystemId)");
        assert_eq!(labels(&earlier), labels(&fields));

        let second = complete(&ws, "Cust.SetCurrentKey(SystemId, |)");
        assert_eq!(labels(&second), labels(&fields));
        let field = second.iter().find(|item| item.label == "EnD").unwrap();
        assert_eq!(field.insert_text.as_deref(), Some("\"EnD\""));
    }

    #[test]
    fn record_field_arguments_quote_reserved_words_without_changing_values() {
        use crate::resolution::test_support::{field, table_entry};
        let ws = Workspace::new();
        ws.symbols.add_entries(&[
            table_entry(18, "Customer", vec![field(1, "EnD", "Boolean")]),
            table_entry(27, "Item", vec![field(1, "OtherOnly", "Integer")]),
        ]);
        for call in [
            "Cust.Validate(|)",
            "Cust.SetFilter(|)",
            "Cust.SetRange(|)",
            "Cust.SetCurrentKey(SystemId, |)",
        ] {
            let items = complete(&ws, call);
            assert!(!labels(&items).contains(&"OtherOnly"), "{call}");
            let field = items.iter().find(|item| item.label == "EnD").unwrap();
            assert_eq!(field.insert_text.as_deref(), Some("\"EnD\""), "{call}");
        }
        assert_eq!(
            labels(&complete(&ws, r#"Cust.Validate("EnD", |)"#)),
            ["Enabled", "false", "true"]
        );
    }

    #[test]
    fn record_field_arguments_use_the_target_even_for_repeated_and_value_arguments() {
        use crate::resolution::test_support::{field, table_entry};
        let ws = Workspace::new();
        ws.symbols.add_entries(&[table_entry(
            18,
            "Customer",
            vec![field(1, "No.", "Code[20]"), field(2, "Blocked", "Boolean")],
        )]);
        for call in [
            "Cust.SetRange(|)",
            "Cust.TestField(|)",
            "Cust.Validate(|)",
            r#"Cust.SetCurrentKey("No.", |)"#,
        ] {
            let items = complete(&ws, call);
            assert!(
                items
                    .iter()
                    .all(|entry| entry.kind == CompletionKind::Field),
                "{call}"
            );
            assert!(labels(&items).contains(&"Blocked"), "{call}");
            assert_eq!(
                items
                    .iter()
                    .find(|e| e.label == "No.")
                    .unwrap()
                    .insert_text
                    .as_deref(),
                Some("\"No.\"")
            );
        }
        for call in [
            "Cust.SetRange(Blocked, |)",
            "Cust.SetRange(Blocked, true, |)",
            "Cust.Validate(Blocked, |)",
        ] {
            assert_eq!(
                labels(&complete(&ws, call)),
                ["Enabled", "false", "true"],
                "{call}"
            );
        }
        // A name-only fallback has no return type or parameter list.
        // It remains useful for browsing, but cannot supply a Boolean.
        assert!(labels(&complete(&ws, "Cust.|")).contains(&"SetRange"));
        assert_eq!(labels(&complete(&ws, "SetFlag(Cust.|)")), ["Blocked"]);
    }
}
