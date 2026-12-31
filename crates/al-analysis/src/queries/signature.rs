//! Signature help query.

use al_emit::type_text::{ConversionContext, TypeShape};
use al_syntax::{binding, context::CallSite, IdentifierText};
use std::borrow::Cow;
use std::sync::Arc;

use url::Url;

use super::call_context::CallContext;
use super::Position;
use crate::resolution;
use al_workspace::{Workspace, WorkspaceStateError};

/// A parameter in a signature help display (label + optional docs).
/// Distinct from al_syntax::ParameterInfo which holds parsed name/type/is_var.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SignatureParameterInfo {
    // Preserve the decoded name. Display labels can contain var, quotes,
    // colons and commas and cannot be split safely for inlay hints.
    #[serde(skip)]
    pub(super) name: String,
    #[serde(skip)]
    pub(crate) type_name: String,
    #[serde(skip)]
    pub(crate) is_var: bool,
    #[serde(skip)]
    pub(super) is_optional: bool,
    #[serde(skip)]
    pub(super) is_params: bool,
    pub label: String,
    pub documentation: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SignatureInfo {
    /// A decoded AL name may itself contain parentheses. The formatted
    /// label is for display, never the source of the return type.
    #[serde(skip)]
    pub(super) return_type: Option<String>,
    pub label: String,
    pub documentation: Option<String>,
    pub parameters: Vec<SignatureParameterInfo>,
    #[serde(rename = "activeParameter")]
    pub active_parameter: Option<u32>,
}

impl SignatureInfo {
    /// AL metadata declares a params array once. The editor indexes the
    /// declaration, while the syntax tree indexes each supplied argument.
    fn parameter_index(&self, argument: usize) -> Option<usize> {
        let last = self.parameters.len().checked_sub(1)?;
        (argument <= last || self.parameters[last].is_params).then_some(argument.min(last))
    }

    pub(super) fn parameter_at(&self, argument: usize) -> Option<&SignatureParameterInfo> {
        self.parameter_index(argument)
            .map(|index| &self.parameters[index])
    }

    pub(super) fn accepts_arity(&self, count: usize) -> bool {
        match self.parameters.get(count..) {
            Some(remaining) => remaining.iter().all(|p| p.is_optional),
            None => self.parameters.last().is_some_and(|p| p.is_params),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SignatureHelpResult {
    pub signatures: Vec<SignatureInfo>,
    #[serde(rename = "activeSignature")]
    pub active_signature: Option<u32>,
    #[serde(rename = "activeParameter")]
    pub active_parameter: Option<u32>,
}

/// per-overload primitive; callers collect a `Vec<SignatureInfo>` across all overloads
/// matching a name, then assemble the SignatureHelpResult themselves.
fn build_signature_info_from_method(
    method: &al_symbols::MethodSymbol,
    active_param: u32,
) -> SignatureInfo {
    let params: Vec<SignatureParameterInfo> = method
        .parameters
        .iter()
        .map(|p| SignatureParameterInfo {
            name: p.name.clone(),
            type_name: p.type_name.clone(),
            is_optional: false,
            is_params: false,
            is_var: p.is_var,
            label: p.to_string(),
            documentation: None,
        })
        .collect();
    let params_str: Vec<String> = method.parameters.iter().map(|p| p.to_string()).collect();
    let return_str = method
        .return_type
        .as_ref()
        .map(|r| format!(": {}", r))
        .unwrap_or_default();
    SignatureInfo {
        return_type: method.return_type.clone(),
        label: format!("{}({}){}", method.name, params_str.join("; "), return_str),
        documentation: None,
        parameters: params,
        active_parameter: Some(active_param),
    }
}

/// Pick the index of the signature whose parameter count first exceeds
/// `active_param` — the one most likely to match the partially-typed call.
///
/// If no signature has enough parameters (the user has typed past every
/// overload's max arg count — e.g. `Foo(a, b, c, d, e,` where the longest
/// overload only has 3 params), fall back to the **widest** signature so
/// the editor at least highlights the last valid slot rather than slot 0
/// of the first overload, which usually doesn't even exist in the
/// trailing-arg position.
fn pick_active_signature(signatures: &[SignatureInfo], active_param: u32) -> u32 {
    if let Some(idx) = signatures
        .iter()
        .position(|s| s.parameter_at(active_param as usize).is_some())
    {
        return idx as u32;
    }
    signatures
        .iter()
        .enumerate()
        .max_by_key(|(_, s)| s.parameters.len())
        .map_or(0, |(idx, _)| idx as u32)
}

/// Convert a detail string into `ParameterInfo` entries.
///
/// Uses `parse_detail_params` for paren-depth-aware splitting; `raw_label` from the triple
/// is used as the LSP label so that the `var` modifier is preserved for clients.
fn parse_parameters_from_detail(detail: &str) -> Vec<SignatureParameterInfo> {
    super::parse_detail_params(detail)
        .into_iter()
        .map(|(raw_label, name, type_name)| SignatureParameterInfo {
            name,
            type_name,
            is_optional: false,
            is_params: false,
            is_var: raw_label
                .split_whitespace()
                .next()
                .is_some_and(|word| word.eq_ignore_ascii_case("var")),
            label: raw_label,
            documentation: None,
        })
        .collect()
}

pub fn signature_help(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Result<Option<SignatureHelpResult>, WorkspaceStateError> {
    let builtins = builtin_types(workspace)?;
    Ok(signature_help_at(workspace, uri, position, Some(&builtins)))
}

/// Only serve a signature during startup if the complete overload selection
/// can be computed from the open document.
pub fn signature_help_before_index(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Option<SignatureHelpResult> {
    signature_help_at(workspace, uri, position, None)
}

fn signature_help_at(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
    builtins: Option<&[al_semantic::BuiltinType]>,
) -> Option<SignatureHelpResult> {
    let (text, tree) = al_source::parsing::get_or_parse(&workspace.documents, uri)?;
    let prefix = al_syntax::context::prefix_at(&text, position.line, position.character)?;
    let call = al_syntax::context::call_site_with_tree(prefix, Some(&tree))?;
    let site = CallContext::new(workspace, uri, &text, &tree, position);
    let mut help = help_at(&site, &call, builtins)?;
    // Keep every signature available for cycling in the editor. A typed
    // argument only changes the selection, never the ordering of the list.
    let complete = if help.signatures.len() > 1 {
        site.arguments_at_caret(&call, prefix.len())
    } else {
        None
    };
    let matching = || site.matching_signatures(&call, &help.signatures);
    let selected = if builtins.is_none()
        && complete
            .as_ref()
            .and_then(|args| args.get(call.active_parameter as usize))
            .is_some_and(|range| !site.argument_is_local(range))
    {
        // The parser also accepts a single typed letter as a complete value.
        // If the local siblings already select one overload, resolving that
        // letter against packages cannot select a different one.
        let matches = matching();
        let [only] = matches.as_slice() else {
            return None;
        };
        Some(*only)
    } else {
        complete
            .and_then(|args| site.completed_signature(&args, &help.signatures))
            .or_else(|| matching().into_iter().next())
    };
    let (index, argument) = match selected {
        Some(index) => (index, call.active_parameter as usize),
        None => {
            // No overload has this slot. Keep the widest fallback from help_for,
            // but highlight its last parameter instead of emitting an invalid index.
            let index = help.active_signature? as usize;
            (
                index,
                help.signatures[index].parameters.len().saturating_sub(1),
            )
        }
    };
    help.active_signature = Some(index as u32);
    for signature in &mut help.signatures {
        signature.active_parameter = signature.parameter_index(argument).map(|slot| slot as u32);
    }
    help.active_parameter = help.signatures[index].active_parameter;
    Some(help)
}

pub(super) fn builtin_types(
    workspace: &Workspace,
) -> Result<Arc<Vec<al_semantic::BuiltinType>>, WorkspaceStateError> {
    workspace
        .builtins
        .read()
        .map(|guard| Arc::clone(&guard))
        .map_err(|_| WorkspaceStateError::Poisoned {
            component: "builtins",
        })
}

pub(super) fn help_at(
    site: &CallContext<'_>,
    call: &al_syntax::context::CallSite<'_>,
    builtins: Option<&[al_semantic::BuiltinType]>,
) -> Option<SignatureHelpResult> {
    let name = call.name.unquote_identifier();
    let target = call_target(site, call, builtins.is_some()).ok()?;
    let active = call.active_parameter;
    if al_syntax::language_data::is_record_method(&name) || binding::takes_field_argument(&name, 0)
    {
        // A bare call can resolve through a page in a dependency. Defer
        // until the workspace is ready rather than showing a shadowed local.
        let types = builtins?;
        if let Some(record) = record_for_target(site, call, &target).ok()? {
            return record.help(site, call, types);
        }
    }
    match target {
        CallTarget::Member(receiver, _) => {
            return receiver_signatures(site, &receiver, &name, active, true)
        }
        CallTarget::Unknown => return None,
        CallTarget::Local => {}
    }

    let signatures = local_signatures(site, &name, active);
    if let Some(result) = help_for(signatures, active) {
        if builtins.is_none() && result.signatures.len() > 1 {
            let others = site.other_arguments(call);
            if others
                .as_deref()
                .unwrap_or(&call.previous_arguments)
                .iter()
                .enumerate()
                .any(|(i, range)| {
                    i != call.active_parameter as usize && !site.argument_is_local(range)
                })
            {
                return None;
            }
        }
        return Some(result);
    }
    let builtins = builtins?;
    if call.before_name.ends_with('.') {
        // An explicit 'this' can bind an instance method such as Run.
        // The owner's own declarations won above. Never try a global.
        let receiver = site.resolve_text("this").ok()??;
        return builtin_signatures(site, &receiver, &name, active);
    }
    help_for(global_signatures(site, builtins, &name, active), active)
}

/// Use the same optional and variadic parameters for a call used as a
/// value as for signature help inside its parentheses.
pub(super) fn global_signatures(
    site: &CallContext<'_>,
    builtins: &[al_semantic::BuiltinType],
    name: &str,
    active: u32,
) -> Vec<SignatureInfo> {
    resolution::globals::named(builtins, site.target(), name)
        .map(|function| builtin_signature(function, active))
        .collect()
}

fn builtin_signature(function: resolution::globals::Function<'_>, active: u32) -> SignatureInfo {
    match function {
        resolution::globals::Function::Compiler(method) => {
            builtin_signature_info("", method, active)
        }
        resolution::globals::Function::Documented(function) => {
            documented_signature(function, active)
        }
    }
}

pub(super) fn for_candidate(method: resolution::completion::Callable<'_>) -> SignatureInfo {
    use resolution::completion::Callable;
    match method {
        Callable::Source(child, declaration) => source_signature(child, declaration, 0),
        Callable::Package(method) => build_signature_info_from_method(method, 0),
        Callable::Builtin(method) => builtin_signature(method, 0),
    }
}

fn documented_signature(
    function: &al_syntax::language_data::BuiltinFunction,
    active: u32,
) -> SignatureInfo {
    let parameters = function
        .parameters
        .iter()
        .map(|parameter| SignatureParameterInfo {
            name: parameter.name.clone(),
            // Before the toolchain loads, the documentation describes even
            // the array operands as Any. Keep their rank open while applying
            // the same element constraints as a live call.
            type_name: match (function.name.as_str(), parameter.r#type.as_str()) {
                ("ArrayLen" | "CopyArray", "Any") => "array[] of Joker".into(),
                ("CompressArray", "Any") => "array[] of Text".into(),
                _ => parameter.r#type.clone(),
            },
            is_optional: !parameter.required,
            is_params: parameter.variadic,
            is_var: false,
            label: format!("{}: {}", parameter.name, parameter.r#type),
            documentation: (!parameter.description.is_empty())
                .then(|| parameter.description.clone()),
        })
        .collect();
    SignatureInfo {
        return_type: function.return_type.clone(),
        label: function.signature.clone(),
        documentation: Some(function.description.clone()),
        parameters,
        active_parameter: Some(active),
    }
}

enum CallTarget<'a> {
    Local,
    Member(resolution::ResolvedType, Cow<'a, str>),
    Unknown,
}

/// A member call never falls back to an unrelated global or local. Resolve
/// the chain once, including when a record method has a user overload.
fn call_target<'a>(
    site: &CallContext<'a>,
    call: &CallSite<'_>,
    indexed: bool,
) -> Result<CallTarget<'a>, WorkspaceStateError> {
    if !call.before_name.ends_with('.') {
        return Ok(CallTarget::Local);
    }
    let parsed =
        resolution::access_path::Receiver::before_dot(site.tree, site.text, call.before_name.len());
    let expr = if let Some(receiver) = parsed {
        Cow::Borrowed(receiver.text(site.text).unwrap_or_default())
    } else {
        Cow::Owned(receiver_from_prefix(call).unwrap_or_default())
    };
    if expr.eq_ignore_ascii_case("this") {
        return Ok(CallTarget::Local);
    }
    if !indexed {
        return Ok(CallTarget::Unknown);
    }
    let receiver = match parsed {
        Some(receiver) => site.resolve_chain(receiver)?,
        None => site.resolve_text(&expr)?,
    };
    Ok(receiver.map_or(CallTarget::Unknown, |ty| CallTarget::Member(ty, expr)))
}

fn receiver_from_prefix(call: &CallSite<'_>) -> Option<String> {
    let before = call.before_name.rsplit('\n').next()?;
    let (receiver, kind) = resolution::access_path::receiver_before_operator(before)?;
    (kind == resolution::AccessKind::Member).then_some(receiver)
}

fn help_for(signatures: Vec<SignatureInfo>, active: u32) -> Option<SignatureHelpResult> {
    (!signatures.is_empty()).then(|| SignatureHelpResult {
        active_signature: Some(pick_active_signature(&signatures, active)),
        active_parameter: Some(active),
        signatures,
    })
}

fn source_signature(
    child: &al_syntax::SyntaxDocumentSymbol,
    declaration: Option<tree_sitter::Node<'_>>,
    active: u32,
) -> SignatureInfo {
    let detail = child.detail.as_deref().unwrap_or("()");
    let mut parameters = parse_parameters_from_detail(detail);
    // Display parameters omit trailing defaults. Resolve them the same
    // way as completion and navigation for both bare and qualified calls.
    if let Some(counts) = declaration.and_then(resolution::calls::parameter_counts) {
        for parameter in parameters.iter_mut().skip(*counts.start()) {
            parameter.is_optional = true;
        }
    }
    SignatureInfo {
        return_type: resolution::type_text::extract_return_type(detail).map(str::to_owned),
        label: format!("{}{}", child.name, detail),
        documentation: None,
        parameters,
        active_parameter: Some(active),
    }
}

pub(super) fn receiver_signatures(
    site: &CallContext<'_>,
    receiver: &resolution::ResolvedType,
    name: &str,
    active: u32,
    public_only: bool,
) -> Option<SignatureHelpResult> {
    let workspace = site.workspace;
    let signatures = declared_signatures(
        workspace,
        site.uri,
        site.position,
        receiver,
        name,
        active,
        public_only,
    );
    help_for(signatures, active).or_else(|| builtin_signatures(site, receiver, name, active))
}

fn builtin_signatures(
    site: &CallContext<'_>,
    receiver: &resolution::ResolvedType,
    name: &str,
    active: u32,
) -> Option<SignatureHelpResult> {
    let workspace = site.workspace;
    let cache = workspace.semantic_cache.read().ok()?;
    let builtin = resolution::members::builtin_for(&cache, receiver)?;
    let owner = receiver
        .type_name
        .strip_suffix("Class")
        .unwrap_or(&receiver.type_name);
    let signatures =
        resolution::members::builtin_methods(workspace, Some(site.uri), builtin, receiver)
            .filter(|method| method.name.is_identifier(name))
            .map(|method| builtin_signature_info(owner, &method, active))
            .collect();
    help_for(signatures, active)
}

pub(super) fn local_signatures(
    site: &CallContext<'_>,
    name: &str,
    active: u32,
) -> Vec<SignatureInfo> {
    site.procedures()
        .filter(|child| child.name.is_identifier(name))
        .map(|child| source_signature(child, site.procedure_node(child), active))
        .collect()
}

fn declared_signatures(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
    receiver: &resolution::ResolvedType,
    name: &str,
    active: u32,
    public_only: bool,
) -> Vec<SignatureInfo> {
    let mut signatures = Vec::new();
    if let Some(subtype) = receiver.type_subtype.as_deref() {
        if workspace
            .file_index
            .procedures
            .contains_key(&name.identifier_key())
        {
            resolution::workspace_objects::visit_receiver_sources(
                workspace,
                receiver,
                Some((uri, position)),
                |mut source| {
                    source.external |= public_only;
                    for (child, declaration) in source.procedures(Some(name), None) {
                        signatures.push(source_signature(child, declaration, active));
                    }
                },
            );
        }
        for object in resolution::members::composed_members_for(
            workspace,
            subtype,
            &receiver.type_name,
            Some((uri, position)),
        ) {
            signatures.extend(
                object
                    .methods()
                    .filter(|method| method.name.is_identifier(name))
                    .map(|method| build_signature_info_from_method(method, active)),
            );
        }
    }
    signatures
}

/// Go-to-definition may return a sole wrong-arity declaration, or no
/// declaration for an ambiguous overload. Neither determines whether an
/// explicit record call can safely be treated as a platform field method.
pub(crate) fn shadows_record_method(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
    receiver: &resolution::ResolvedType,
    name: &str,
    count: Option<usize>,
) -> bool {
    declared_signatures(workspace, uri, position, receiver, name, 0, true)
        .iter()
        .any(|sig| count.is_none_or(|n| sig.accepts_arity(n)))
}

pub(super) struct RecordCall<'a> {
    pub receiver: resolution::ResolvedType,
    pub overloads: Vec<SignatureInfo>,
    pub owner: RecordOwner<'a>,
}

/// Only a table's own unqualified call looks up variables before its
/// fields in a field argument. In an implicit WITH, the same variable
/// can still hide the field in the *value* argument.
pub(super) enum RecordOwner<'a> {
    Qualified(Cow<'a, str>),
    With(&'a str),
    Implicit,
    Table,
}

/// The table's own code can call a private overload alongside the platform
/// method. An explicit record (even Rec) only exposes public procedures.
/// A WITH or implicit record takes precedence over the caller's locals.
pub(super) fn record_call<'a>(
    site: &CallContext<'a>,
    call: &CallSite<'_>,
) -> Result<Option<RecordCall<'a>>, WorkspaceStateError> {
    record_for_target(site, call, &call_target(site, call, true)?)
}

fn record_for_target<'a>(
    site: &CallContext<'a>,
    call: &CallSite<'_>,
    target: &CallTarget<'a>,
) -> Result<Option<RecordCall<'a>>, WorkspaceStateError> {
    use resolution::members::{implicit_tables, record_type};
    let name = call.name.unquote_identifier();
    let member = |receiver: resolution::ResolvedType, owner| {
        let overloads = declared_signatures(
            site.workspace,
            site.uri,
            site.position,
            &receiver,
            &name,
            call.active_parameter,
            true,
        );
        RecordCall {
            receiver,
            overloads,
            owner,
        }
    };
    match target {
        CallTarget::Member(receiver, expr) => {
            return Ok(receiver
                .type_name
                .eq_ignore_ascii_case("Record")
                .then(|| member(receiver.clone(), RecordOwner::Qualified(expr.clone()))))
        }
        CallTarget::Unknown => return Ok(None),
        CallTarget::Local => {}
    }
    let explicit = call.before_name.ends_with('.');
    let Some(node) = site.call_node(call) else {
        return Ok(None);
    };
    if !explicit {
        for value in binding::with_records(node) {
            if let Ok(expr) = value.utf8_text(site.text.as_bytes()) {
                if let Some(receiver) = site
                    .resolve_text(expr)?
                    .filter(|ty| ty.type_name.eq_ignore_ascii_case("Record"))
                {
                    return Ok(Some(member(receiver, RecordOwner::With(expr))));
                }
            }
        }
        if let Some(table) = implicit_tables(site.workspace, site.uri, &site.resolver, node)
            .into_iter()
            .next()
        {
            return Ok(Some(member(record_type(table), RecordOwner::Implicit)));
        }
    }
    Ok(binding::ancestors(node)
        .find(|&n| binding::is_table(n))
        .and_then(|object| binding::table_name(object, site.text.as_bytes()))
        .map(|table| RecordCall {
            receiver: record_type(table),
            owner: if explicit {
                RecordOwner::Qualified(Cow::Borrowed("this"))
            } else {
                RecordOwner::Table
            },
            overloads: local_signatures(site, &name, call.active_parameter),
        }))
}

/// A SetFilter format string is always text. Each following placeholder
/// has the field's type. ModifyAll's optional RunTrigger stays Boolean.
pub(super) fn takes_field_value(name: &str, index: u32) -> bool {
    match name.to_ascii_lowercase().as_str() {
        "setrange" => matches!(index, 1 | 2),
        "setfilter" => index >= 2,
        "testfield" | "validate" | "modifyall" => index == 1,
        _ => false,
    }
}

impl RecordCall<'_> {
    /// AL accepts GlobalRow and this.GlobalRow interchangeably until a
    /// declaration hides the global. Rec, xRec and copies are distinct.
    pub(super) fn owns_field(&self, site: &CallContext<'_>, qualifier: &str) -> bool {
        let owner = match &self.owner {
            RecordOwner::Qualified(name) => name.as_ref(),
            RecordOwner::With(name) => name,
            RecordOwner::Implicit | RecordOwner::Table => "Rec",
        };
        let [(left, a), (right, b)] =
            [owner, qualifier].map(
                |value| match resolution::type_text::split_last(value, ".") {
                    Some((prefix, field)) if prefix.trim().is_identifier("this") => {
                        (field.unquote_identifier(), true)
                    }
                    _ => (value.unquote_identifier(), false),
                },
            );
        left.is_identifier(&right)
            && (a == b
                || site
                    .resolver
                    .resolve_type(&left, site.position.into())
                    .is_some_and(|v| v.scope == al_syntax::VariableScope::Global))
    }

    // A table can declare Validate(Date, Boolean) as well as exposing the
    // platform Validate(Field, Value). A Date field keeps both choices.
    pub(super) fn bind_field(
        &mut self,
        site: &CallContext<'_>,
        call: &CallSite<'_>,
    ) -> Result<Option<String>, WorkspaceStateError> {
        let first =
            if let Some((lhs, rhs)) = resolution::type_text::split_last(call.first_argument, ".") {
                if !self.owns_field(site, lhs) {
                    return Ok(None);
                }
                rhs.trim()
            } else {
                if matches!(self.owner, RecordOwner::Table)
                    && site
                        .resolver
                        .resolve_type(
                            &call.first_argument.unquote_identifier(),
                            site.position.into(),
                        )
                        .is_some()
                {
                    return Ok(None);
                }
                call.first_argument
            }
            .unquote_identifier();
        let ty = resolution::completion::field_items(
            site.workspace,
            &self.receiver,
            (site.uri, site.position),
        )?
        .into_iter()
        .find(|field| field.label.is_identifier(&first))
        .and_then(|field| field.detail);
        if let Some(field) = ty.as_deref().filter(|_| !self.overloads.is_empty()) {
            let actual = TypeShape::parse(field);
            self.overloads.retain(|sig| {
                sig.parameters.first().is_some_and(|param| {
                    let context = if param.is_var {
                        ConversionContext::VarArgument
                    } else {
                        ConversionContext::Argument
                    };
                    TypeShape::parse(&param.type_name).accepts_value(&actual, context)
                        != Some(false)
                })
            });
        }
        Ok(ty)
    }

    fn help(
        mut self,
        site: &CallContext<'_>,
        call: &CallSite<'_>,
        builtins: &[al_semantic::BuiltinType],
    ) -> Option<SignatureHelpResult> {
        let name = call.name.unquote_identifier();
        let active = call.active_parameter;
        let field_ty = if active > 0
            && binding::takes_field_argument(&name, 0)
            && (!self.overloads.is_empty()
                || takes_field_value(&name, 1)
                || takes_field_value(&name, 2))
        {
            let field = self.bind_field(site, call).ok()?;
            if field.is_none() && !self.overloads.is_empty() {
                return help_for(self.overloads, active);
            }
            field
        } else {
            None
        };
        let mut signatures = self.overloads;
        if let Some(record) = builtins
            .iter()
            .find(|builtin| builtin.name.eq_ignore_ascii_case("TableClass"))
            .or_else(|| {
                builtins
                    .iter()
                    .find(|builtin| builtin.name.eq_ignore_ascii_case("Record"))
            })
        {
            let start = signatures.len();
            for method in record.methods.iter().filter(|method| {
                method.name.is_identifier(&name) && method.available_in(site.target())
            }) {
                // Extra filter values still occupy slots when symbols for
                // the table have not arrived yet.
                let field = field_ty.as_deref().or_else(|| {
                    (active >= 3 && name.is_identifier("SetFilter")).then_some("Joker")
                });
                let Some(field) = field else {
                    signatures.push(builtin_signature_info("Record", method, active));
                    continue;
                };
                let Some(typed) = field_signature(method, field, active) else {
                    continue;
                };
                // The bridge may give both a specialised and a Joker overload.
                if !signatures[start..].iter().any(|s| s.label == typed.label) {
                    signatures.push(typed);
                }
            }
            if active > 0 && name.is_identifier("TestField") {
                // A missing table definition must not make ErrorInfo the
                // default label for a value. Prefer the generic value until
                // we know the field type. A typed ErrorInfo still wins.
                signatures[start..].sort_by_key(|sig| match sig.parameters.get(1) {
                    Some(p) if p.name.is_identifier("Value") => {
                        u8::from(field_ty.is_none() && !p.type_name.is_identifier("Joker"))
                    }
                    _ => 2,
                });
            }
        }
        help_for(signatures, active)
    }
}

/// The AL metadata describes dependent parameters with Joker and only
/// lists one variadic SetFilter value. Bind the types before rendering both
/// the method label and the individual parameter labels used by the editor.
fn field_signature(
    method: &al_semantic::BuiltinMethod,
    field: &str,
    active: u32,
) -> Option<SignatureInfo> {
    // An Option can have dozens of names. Repeating its list on the field
    // and each value crowds the active parameter out of the signature tip.
    // The value menu already presents the names for this particular field.
    let field = al_syntax::type_resolver::option_keyword(field).unwrap_or(field);
    let mut method = method.clone();
    if method.name.is_identifier("SetFilter") && active >= 3 {
        let value = method.parameters.get(2)?.clone();
        while method.parameters.len() <= active as usize {
            let mut next = value.clone();
            next.name = format!("{}{}", value.name, method.parameters.len() - 1);
            method.parameters.push(next);
        }
    }
    for (index, param) in method.parameters.iter_mut().enumerate() {
        if index == 0 || takes_field_value(&method.name, index as u32) {
            if param.type_name.is_identifier("Joker") {
                param.type_name = field.to_owned();
            } else if param.name.is_identifier("Value") && method.name.is_identifier("TestField") {
                if !param
                    .type_name
                    .is_identifier(TypeShape::parse(field).keyword())
                {
                    return None;
                }
                param.type_name = field.to_owned();
            }
        }
    }
    Some(builtin_signature_info("Record", &method, active))
}

fn builtin_signature_info(
    type_name: &str,
    method: &al_semantic::BuiltinMethod,
    active_param: u32,
) -> SignatureInfo {
    let parameters: Vec<SignatureParameterInfo> = method
        .parameters
        .iter()
        .map(|parameter| SignatureParameterInfo {
            name: parameter.name.clone(),
            type_name: parameter.type_name.clone(),
            is_optional: parameter.is_optional,
            is_params: parameter.is_params,
            is_var: parameter.is_var,
            label: parameter.to_string(),
            documentation: None,
        })
        .collect();
    let mut label = resolution::format_builtin_signature(method);
    if !type_name.is_empty() {
        label = format!("{type_name}.{label}");
    }
    let documentation = if method.documentation.is_empty() {
        None
    } else {
        Some(resolution::format_xml_doc(&method.documentation))
    };
    SignatureInfo {
        return_type: method.return_type.clone(),
        label,
        documentation,
        parameters,
        active_parameter: Some(active_param),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signature_help(
        workspace: &Workspace,
        uri: &Url,
        position: Position,
    ) -> Option<SignatureHelpResult> {
        super::signature_help(workspace, uri, position).unwrap()
    }

    #[test]
    fn signature_help_reports_poisoned_builtins() {
        let ws = Workspace::new();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ws.builtins.write().expect("builtins write lock");
            panic!("poison builtins for test");
        }));

        let error = super::signature_help(
            &ws,
            &Url::parse("file:///test/poisoned-signature.al").expect("uri"),
            Position {
                line: 0,
                character: 0,
            },
        )
        .expect_err("poisoned builtins must fail signature help");
        assert_eq!(
            error.to_string(),
            "workspace state lock 'builtins' is poisoned"
        );
    }

    /// Verify that `parse_parameters_from_detail` correctly turns the detail string produced
    /// by `extract_document_symbols` into individual `ParameterInfo` entries.  This is the
    /// exact shape a workspace procedure has: the label comes back as the trimmed parameter
    /// text (including any `var` prefix) so that LSP clients can highlight the active param.
    #[test]
    fn test_parse_parameters_from_detail_workspace_proc() {
        // Typical workspace procedure detail string: "(var SalesHeader: Record; Preview: Boolean): Boolean"
        let detail = "(var SalesHeader: Record; Preview: Boolean): Boolean";
        let params = parse_parameters_from_detail(detail);

        assert_eq!(
            params.len(),
            2,
            "expected 2 parameters, got {}",
            params.len()
        );
        assert_eq!(params[0].label, "var SalesHeader: Record");
        assert_eq!(params[1].label, "Preview: Boolean");
    }

    #[test]
    fn test_parse_parameters_from_detail_no_params() {
        let params = parse_parameters_from_detail("(): Boolean");
        assert!(
            params.is_empty(),
            "expected empty params for no-arg proc, got {:?}",
            params.iter().map(|p| &p.label).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_parse_parameters_from_detail_single_param() {
        let params = parse_parameters_from_detail("(Value: Text[50])");
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].label, "Value: Text[50]");
    }

    #[test]
    fn test_parse_parameters_from_detail_quoted_name() {
        // AL allows quoted identifiers in parameters
        let params = parse_parameters_from_detail("(\"Sales Line\": Record; Qty: Decimal)");
        assert_eq!(params.len(), 2);
        assert_eq!(params[0].label, "\"Sales Line\": Record");
        assert_eq!(params[1].label, "Qty: Decimal");
    }

    use al_symbols::{MethodSymbol, ParameterSymbol};

    fn make_method(name: &str, params: Vec<&str>, return_type: Option<&str>) -> MethodSymbol {
        MethodSymbol {
            name: name.to_string(),
            parameters: params
                .into_iter()
                .map(|p| ParameterSymbol {
                    name: p.to_string(),
                    type_name: "Text".to_string(),
                    is_var: false,
                })
                .collect(),
            return_type: return_type.map(|s| s.to_string()),
            attributes: vec![],
            is_local: false,
            is_internal: false,
            is_protected: false,
        }
    }

    fn open_at_marker(workspace: &Workspace, code: &str) -> (Url, Position) {
        let (before, _) = code.split_once('|').unwrap();
        let position = Position {
            line: before.matches('\n').count() as u32,
            character: before.rsplit('\n').next().unwrap().encode_utf16().count() as u32,
        };
        let uri = Url::parse("file:///test/calls.al").unwrap();
        workspace
            .documents
            .replace_or_open(uri.clone(), code.replace('|', ""))
            .unwrap();
        (uri, position)
    }

    fn at_marker(workspace: &Workspace, code: &str) -> Option<SignatureHelpResult> {
        let (uri, position) = open_at_marker(workspace, code);
        signature_help(workspace, &uri, position)
    }

    #[test]
    fn namespace_and_using_do_not_hide_local_overloads_or_mix_sibling_objects() {
        let src = r#"namespace Acme.Tools;
using System.IO;

codeunit 50110 Other
{
    local procedure Post(Leak: Date) begin end;
}

codeunit 50111 Caller
{
    local procedure Post(Amount: Decimal) begin end;
    local procedure Post(Amount: Decimal; Preview: Boolean) begin end;

    procedure RunTest()
    begin
        Post(
            Round(1, 2), // ,)
            |true);
    end;
}"#;
        let result = at_marker(&Workspace::new(), src).unwrap();
        assert_eq!(result.signatures.len(), 2, "{result:?}");
        assert_eq!(result.active_parameter, Some(1));
        assert_eq!(result.active_signature, Some(1));
        assert!(result.signatures[1].label.contains("Preview: Boolean"));
        assert!(!result.signatures.iter().any(|s| s.label.contains("Leak")));
    }

    #[test]
    fn a_final_local_value_can_select_an_overload_while_the_index_is_cold() {
        let workspace = Workspace::new();
        for (value, expected) in [
            ("false", Some(0)),
            ("Due", Some(1)),
            ("Due + 1", Some(1)),
            ("(/* 📦 */ Due - 3 * 2)", Some(1)),
            ("20261230D", Some(1)),
            ("Du", None),
            ("/* 📦 */ Due /* note */", Some(1)),
            ("Order.GetDueDate()", None),
            ("Order.Status", None),
        ] {
            let code = format!(
                "codeunit 50110 Dispatcher {{
                    local procedure Route(Flag: Boolean) begin end;
                    local procedure Route(Planned: Date) begin end;
                    procedure RunTest()
                    var Due: Date; Order: Codeunit Dispatch;
                    begin
                        Route({value}|);
                    end;
                }}"
            );
            let (uri, position) = open_at_marker(&workspace, &code);
            let help = signature_help_before_index(&workspace, &uri, position);
            assert_eq!(help.and_then(|h| h.active_signature), expected, "{value}");
        }
    }

    #[test]
    fn replacing_an_argument_defers_nonlocal_siblings_while_the_index_is_cold() {
        let workspace = Workspace::new();
        for (value, expected) in [
            ("Due", Some(0)),
            ("Due + 1", Some(0)),
            ("Due - (/* offset */ -2)", Some(0)),
            ("Due + Order.Delay", None),
            ("false", Some(1)),
            ("Order.GetDueDate()", None),
            ("Order.Status", None),
        ] {
            for current in [
                "|",
                "true|",
                "IsR|",
                "t|rue",
                r#""On "|"Hold""""#,
                r#""On ""Hold"|"""#,
                "this.Is|Ready() /* keep */",
            ] {
                let code = format!(
                    "codeunit 50110 Dispatcher {{
                        local procedure Route(Flag: Boolean; Planned: Date) begin end;
                        local procedure Route(Flag: Boolean; Ready: Boolean) begin end;
                        procedure RunTest()
                        var Due: Date; Order: Codeunit Dispatch;
                        begin
                            Route({current}, {value});
                        end;
                    }}"
                );
                let (uri, position) = open_at_marker(&workspace, &code);
                let help = signature_help_before_index(&workspace, &uri, position);
                assert_eq!(
                    help.and_then(|h| h.active_signature),
                    expected,
                    "{current}, {value}"
                );
            }
        }
    }

    #[test]
    fn startup_menus_match_ready_menus_for_local_expressions_and_assignment() {
        use crate::queries::completions::{completions_before_index, completions_native};
        let workspace = Workspace::new();
        let (version, types) = al_semantic::cache::offline_builtins().unwrap();
        al_workspace::set_builtins(&workspace, types, &version);
        for (statement, wanted) in [
            ("Route(Re|, Due + 1)", Some("Ready")),
            ("Route(Re|, 20261230D)", Some("Ready")),
            ("Route(Re|, Time())", Some("Details")),
            ("Route(Re|, Time)", Some("Details")),
            ("Route(Re|, Today + 1)", Some("Ready")),
            ("Route(Re|, GetDue)", Some("Ready")),
            ("Route(Re|, this.GetDue())", Some("Ready")),
            ("Route(Re|, This.\"Get Due\"())", Some("Ready")),
            ("Route(Re|, this.GetDue)", Some("Ready")),
            ("Route(Re|, Due + (/* 📦 */ -2))", Some("Ready")),
            ("Deliver(Due + 1, Re|)", Some("Ready")),
            ("Due := Re|", Some("Due")),
            ("Ready := Re|", Some("Ready")),
            ("Details := Re|", Some("Details")),
            ("Route(Re|, Order.Due)", None),
            ("Route(Re|, Due + Order.Delay)", None),
            ("Route(Re|, Due + Missing)", None),
            ("Route(Re|, Missing())", None),
            ("Route(Re|, this.Today())", None),
            ("Route(Re|, this.Missing())", None),
            ("Order.Due := Re|", None),
            ("Stage := Re|", None),
            ("Missing := Re|", None),
        ] {
            let code = format!(
                r#"codeunit 50110 Dispatcher {{
                    local procedure Route(Flag: Boolean; Planned: Date) begin end;
                    local procedure Route(Description: Text; Planned: Time) begin end;
                    local procedure Deliver(Planned: Date; Flag: Boolean) begin end;
                    local procedure Deliver(Planned: Time; Description: Text) begin end;
                    local procedure GetDue(): Date begin exit(0D); end;
                    local procedure "Get Due"(): Date begin exit(0D); end;
                    procedure RunTest()
                    var
                        Due: Date;
                        Ready: Boolean;
                        Details: Text[50];
                        Order: Record "Sales Header";
                        Stage: Enum "Delivery Stage";
                    begin
                        /* 📦 */ {statement};
                    end;
                }}"#
            );
            let (uri, pos) = open_at_marker(&workspace, &code);
            let source = workspace.documents.get_text_arc(&uri).unwrap();
            let early = completions_before_index(&workspace, &uri, &source, pos).unwrap();
            let Some(label) = wanted else {
                assert!(early.is_none(), "needs the index: {statement}");
                continue;
            };
            let early = early.unwrap_or_else(|| panic!("waited for the index: {statement}"));
            assert!(early.iter().any(|item| item.label == label), "{statement}");
            let ready = completions_native(&workspace, &uri, pos).unwrap();
            assert_eq!(
                serde_json::to_value(&early).unwrap(),
                serde_json::to_value(&ready).unwrap(),
                "{statement}"
            );
        }
    }

    #[test]
    fn date_arithmetic_on_either_side_of_the_cursor_selects_the_matching_signature() {
        let ws = Workspace::new();
        for (call, active) in [
            ("Route(|, Due + 1)", 0),
            ("Route(En|abled, Due + /* days */ 2 * Steps)", 0),
            ("Route(Due - 1, |)", 1),
            ("Route(Due - (/* days */ -Steps), |)", 1),
            ("Route(|, Due + (Time() - Time))", 0),
            ("Route((Due + 1), En|abled)", 1),
        ] {
            let declarations = [
                "local procedure Route(Flag: Boolean; WhenDue: Date) begin end;",
                "local procedure Route(WhenDue: Date; Flag: Boolean) begin end;",
            ];
            for first in [0, 1] {
                let src = format!(
                    "codeunit 50100 Dispatcher {{ {} {}
                        procedure RunTest()
                        var Due: Date; Steps: Integer; Enabled: Boolean;
                        begin {call}; end;
                    }}",
                    declarations[first],
                    declarations[1 - first],
                );
                let help = at_marker(&ws, &src).unwrap();
                assert_eq!(help.signatures.len(), 2);
                assert_eq!(help.active_parameter, Some(active));
                let selected = help.active_signature.unwrap() as usize;
                let parameter = &help.signatures[selected].parameters[active as usize];
                assert_eq!(parameter.label, "Flag: Boolean", "{call}: {help:?}");
            }
        }
    }

    #[test]
    fn previous_arguments_select_the_displayed_overload_without_hiding_alternatives() {
        let ws = Workspace::new();
        for (argument, selected) in [
            ("Cust", 1),
            ("false", 0),
            ("/* customer, */ Cust", 1),
            ("Price > 100", 0),
            ("Unknown", 0),
        ] {
            let src = format!(
                r#"codeunit 50100 Dispatcher
{{
    local procedure Route(Flag: Boolean; Due: Date) begin end;
    local procedure Route(Recipient: Record Customer; Ready: Boolean) begin end;
    procedure RunTest()
    var
        Cust: Record Customer;
        Price: Decimal;
    begin
        Route({argument}, |);
    end;
}}"#
            );
            let help = at_marker(&ws, &src).unwrap();
            assert_eq!(help.active_parameter, Some(1));
            assert_eq!(help.signatures.len(), 2);
            assert_eq!(
                help.active_signature,
                Some(selected),
                "{argument}: {help:?}"
            );
            assert!(help.signatures[0].label.contains("Due: Date"));
            assert!(help.signatures[1].label.contains("Ready: Boolean"));
        }
    }

    #[test]
    fn extra_commas_keep_the_widest_signature_highlight_in_bounds() {
        let ws = Workspace::new();
        for (call, count, selected, expected) in [
            ("Route(42, |)", 2, 1, Some(1)),
            ("Route(42, true, |)", 2, 1, Some(2)),
            ("Route(42, true, 'a,b', |)", 2, 1, Some(2)),
            ("Route(42, true, 'a,b', , |)", 2, 1, Some(2)),
            ("Empty(|)", 1, 0, None),
        ] {
            let src = format!(
                "codeunit 50100 Dispatcher {{
                    local procedure Route(Flag: Boolean; Due: Date; Count: Integer) begin end;
                    local procedure Route(Amount: Integer; Ready: Boolean; Note: Text) begin end;
                    local procedure Empty() begin end;
                    procedure RunTest() begin {call}; end;
                }}"
            );
            let help = at_marker(&ws, &src).unwrap();
            assert_eq!(help.active_signature, Some(selected), "{call}");
            assert_eq!(help.active_parameter, expected, "{call}");
            assert_eq!(help.signatures.len(), count, "{call}");
            for signature in help.signatures {
                assert_eq!(signature.active_parameter, expected, "{call}");
            }
        }
    }

    #[test]
    fn packaged_receivers_need_no_workspace_source_and_respect_kind_and_visibility() {
        let ws = Workspace::new();
        let mut local = make_method("Lookup", vec!["Hidden"], None);
        local.is_local = true;
        let mut internal = make_method("Lookup", vec!["PrivateKey", "Scope"], None);
        internal.is_internal = true;
        let mut internal_only = make_method("PrivateLookup", vec!["Key"], None);
        internal_only.is_internal = true;
        let entry = |kind, method| al_symbols::SymbolEntry {
            kind,
            id: 50122,
            name: "Buffer".into(),
            package: "Example".into(),
            methods: vec![
                method,
                local.clone(),
                internal.clone(),
                internal_only.clone(),
            ],
            ..Default::default()
        };
        ws.symbols.add_entries(&[
            entry(
                al_symbols::ObjectKind::Page,
                make_method("Lookup", vec!["WrongPage"], None),
            ),
            entry(
                al_symbols::ObjectKind::Table,
                make_method("Lookup", vec!["CorrectTable"], None),
            ),
        ]);
        let result = at_marker(&ws, "codeunit 50110 C\n{\n    procedure P(Buf: Record Buffer)\n    begin\n        Buf.Lookup(|);\n    end;\n}").unwrap();
        assert_eq!(result.signatures.len(), 1, "{result:?}");
        assert_eq!(result.signatures[0].label, "Lookup(CorrectTable: Text)");
        assert!(at_marker(
            &ws,
            "codeunit 50110 C { procedure P(Buf: Record Buffer) begin Buf.PrivateLookup(|); end; }"
        )
        .is_none());
    }

    #[test]
    fn only_accessible_workspace_overloads_are_shown() {
        let ws = Workspace::new();
        ws.file_index.add_file("/test/worker.al".into(),
            "codeunit 50101 Worker\n{\n    local procedure Act(Secret: Text) begin end;\n    procedure Act(Preview: Boolean) begin end;\n    internal procedure Act(Amount: Decimal) begin end;\n}".into());
        let result = at_marker(&ws, "codeunit 50102 C\n{\n    procedure P(W: Codeunit Worker)\n    begin\n        W.Act(|);\n    end;\n}").unwrap();
        assert_eq!(result.signatures.len(), 2, "{result:?}");
        assert!(!result.signatures.iter().any(|s| s.label.contains("Secret")));
    }

    #[test]
    fn builtin_methods_are_bound_to_the_receiver_and_its_generic_parameters() {
        let ws = Workspace::new();
        let types = serde_json::from_str(r#"[
            {"name":"FieldRefClass","methods":[{"name":"TestField","returnType":"None"}]},
            {"name":"TableClass","methods":[{"name":"TestField","parameters":[{"name":"Field","typeName":"Joker"}]}]},
            {"name":"ListClass","methods":[{"name":"Add","parameters":[{"name":"Value","typeName":"T"}]}]},
            {"name":"DictionaryClass","methods":[{"name":"Get","parameters":[{"name":"Key","typeName":"TKey"}],"returnType":"TValue"}]},
            {"name":"TextClass","methods":[{"name":"Contains","returnType":"Boolean"},{"name":"CopyStr","isStatic":true,"returnType":"Text"}]}
        ]"#).unwrap();
        al_workspace::set_builtins(&ws, types, "fixture");
        let check = |call: &str| {
            at_marker(&ws, &format!("codeunit 50100 C\n{{\n    procedure P(Rec2: Record Customer; Txt: Text)\n    var\n        L: List of [Integer];\n        D: Dictionary of [Code[20], List of [Text]];\n    begin\n        {call}(|);\n    end;\n}}"))
        };
        for (call, expected) in [
            ("Rec2.TestField", "Record.TestField(Field: Joker)"),
            ("L.Add", "List of [Integer].Add(Value: Integer)"),
            (
                "D.Get",
                "Dictionary of [Code[20], List of [Text]].Get(Key: Code[20]): List of [Text]",
            ),
            ("Txt.Contains", "Text.Contains(): Boolean"),
            ("Text.CopyStr", "Text.CopyStr(): Text"),
        ] {
            let help = check(call).unwrap_or_else(|| panic!("no help for {call}"));
            assert_eq!(help.signatures.len(), 1);
            assert_eq!(help.signatures[0].label, expected);
        }
        for call in [
            "Unknown.TestField",
            "Txt.CopyStr",
            "Txt.TestField",
            "Text.Contains",
            "TestField",
        ] {
            assert!(check(call).is_none(), "unexpected help for {call}");
        }
    }

    /// collecting per-overload SignatureInfo from MethodSymbol must
    /// produce one entry per overload — the building block for the
    /// overload-collection upgrade applied to the package-symbol path.
    #[test]
    fn build_signature_info_emits_one_per_overload() {
        let m_zero = make_method("Send", vec![], Some("Boolean"));
        let m_one = make_method("Send", vec!["Address"], Some("Boolean"));
        let m_two = make_method("Send", vec!["Address", "Subject"], Some("Boolean"));

        let s0 = build_signature_info_from_method(&m_zero, 0);
        let s1 = build_signature_info_from_method(&m_one, 0);
        let s2 = build_signature_info_from_method(&m_two, 0);

        assert_eq!(s0.label, "Send(): Boolean");
        assert_eq!(s1.label, "Send(Address: Text): Boolean");
        assert_eq!(s2.label, "Send(Address: Text; Subject: Text): Boolean");

        // Active parameter mirrors the request — clients use this to
        // highlight which slot the cursor is in.
        assert_eq!(s0.active_parameter, Some(0));
        assert_eq!(s1.active_parameter, Some(0));
        assert_eq!(s2.active_parameter, Some(0));
    }

    /// pick_active_signature returns the index of the first signature
    /// whose parameter count exceeds active_param — the most-likely-overload
    /// rule used by both signature_help and resolve_receiver_signature.
    #[test]
    fn pick_active_signature_picks_first_compatible_overload() {
        let m0 = make_method("Send", vec![], Some("Boolean"));
        let m1 = make_method("Send", vec!["A"], Some("Boolean"));
        let m2 = make_method("Send", vec!["A", "B"], Some("Boolean"));

        let s0 = build_signature_info_from_method(&m0, 1);
        let s1 = build_signature_info_from_method(&m1, 1);
        let s2 = build_signature_info_from_method(&m2, 1);

        let sigs = vec![s0, s1, s2];

        // active_param = 1 — the cursor is at the second slot. The
        // 2-arg overload is the first whose parameter count > 1.
        assert_eq!(pick_active_signature(&sigs, 1), 2);
        // active_param = 0 — even the no-arg overload satisfies > 0
        // for the 1-arg one (params.len() == 1 > 0). Index 1 is first match.
        assert_eq!(pick_active_signature(&sigs, 0), 1);
    }

    /// when no signature has enough parameters for the
    /// requested `active_param`, fall back to the **widest** overload
    /// rather than the first (index 0). This way the editor's
    /// parameter-highlight at least lands inside a real argument list
    /// instead of the first overload's nonexistent slot 0.
    #[test]
    fn pick_active_signature_falls_back_to_widest_when_no_match() {
        let m0 = make_method("Send", vec![], Some("Boolean"));
        let m1 = make_method("Send", vec!["A"], Some("Boolean"));

        let s0 = build_signature_info_from_method(&m0, 5);
        let s1 = build_signature_info_from_method(&m1, 5);

        let sigs = vec![s0, s1];

        // active_param = 5 — neither overload has 6 parameters. m1 has
        // the widest (1 param), so its index (1) should be picked. The
        // previous behaviour returned 0 which is the no-arg overload —
        // a worse UI choice because slot 5 doesn't exist there either.
        assert_eq!(pick_active_signature(&sigs, 5), 1);
    }

    #[test]
    fn pick_active_signature_widest_with_ties_picks_last() {
        // when two overloads tie on parameter count and
        // neither accommodates `active_param`, the fallback picks one
        // of them — the exact one isn't load-bearing for the user. The
        // implementation uses `Iterator::max_by_key`, which by Rust's
        // documented behaviour returns the LAST maximum, so the second
        // tied overload wins. This test pins that behaviour so a future
        // refactor that switches to e.g. a fold-based first-wins
        // doesn't silently flip the choice.
        let m0 = make_method("Send", vec!["A", "B"], Some("Boolean"));
        let m1 = make_method("Send", vec!["C", "D"], Some("Boolean"));

        let s0 = build_signature_info_from_method(&m0, 7);
        let s1 = build_signature_info_from_method(&m1, 7);

        assert_eq!(pick_active_signature(&[s0, s1], 7), 1);
    }

    #[test]
    fn build_signature_info_no_return_type_omits_colon() {
        let m = make_method("DoWork", vec!["A", "B"], None);
        let s = build_signature_info_from_method(&m, 1);

        assert_eq!(s.label, "DoWork(A: Text; B: Text)");
        assert!(
            !s.label.contains(':') || s.label.contains(": Text"),
            "no return-type colon should be appended, label = {}",
            s.label
        );
        assert_eq!(s.parameters.len(), 2);
        assert_eq!(s.parameters[0].label, "A: Text");
        assert!(s.documentation.is_none());
        assert!(s.parameters.iter().all(|p| p.documentation.is_none()));
    }

    #[test]
    fn build_signature_info_preserves_var_modifier() {
        let m = MethodSymbol {
            name: "Modify".to_string(),
            parameters: vec![ParameterSymbol {
                name: "Rec".to_string(),
                type_name: "Record".to_string(),
                is_var: true,
            }],
            return_type: Some("Boolean".to_string()),
            attributes: vec![],
            is_local: false,
            is_internal: false,
            is_protected: false,
        };
        let s = build_signature_info_from_method(&m, 0);

        assert_eq!(s.label, "Modify(var Rec: Record): Boolean");
        assert_eq!(s.parameters.len(), 1);
        assert_eq!(s.parameters[0].label, "var Rec: Record");
    }

    #[test]
    fn build_signature_info_forwards_out_of_range_active_param() {
        let m = make_method("Tiny", vec!["A"], Some("Integer"));
        let s = build_signature_info_from_method(&m, 99);
        assert_eq!(s.active_parameter, Some(99));
    }

    #[test]
    fn pick_active_signature_empty_slice_returns_zero() {
        assert_eq!(pick_active_signature(&[], 0), 0);
        assert_eq!(pick_active_signature(&[], 42), 0);
    }

    #[test]
    fn pick_active_signature_single_matching_overload() {
        let m = make_method("Solo", vec!["A", "B", "C"], Some("Boolean"));
        let s = build_signature_info_from_method(&m, 1);
        assert_eq!(pick_active_signature(&[s], 1), 0);
    }

    #[test]
    fn parse_parameters_from_detail_no_parens() {
        assert!(parse_parameters_from_detail("DoWork").is_empty());
        assert!(parse_parameters_from_detail("").is_empty());
    }

    #[test]
    fn parse_parameters_from_detail_nested_parens_in_type() {
        let detail = "(Items: List of [Integer]; Opt: Option(A,B,C)): Boolean";
        let params = parse_parameters_from_detail(detail);
        assert_eq!(params.len(), 2, "got {:?}", params);
        assert_eq!(params[0].label, "Items: List of [Integer]");
        assert_eq!(params[1].label, "Opt: Option(A,B,C)");
    }

    use al_workspace::Workspace;

    const SRC: &str = "codeunit 50100 \"Sig CU\"\n{\n    procedure Compute(Amount: Decimal; Factor: Integer): Decimal\n    begin\n    end;\n\n    procedure Run()\n    begin\n        Compute(\n    end;\n}\n";

    /// `Cust.Modify(` names the record method, not the same-named procedure
    /// next to it in the file. `Get`, `Run`, `Init`, `Insert`, `Delete`,
    /// `Validate` and `Find` collide the same way.
    #[test]
    fn a_receiver_qualified_call_does_not_answer_with_a_same_named_local_procedure() {
        const SHADOWED: &str = "codeunit 50100 \"Ship Mgt\"\n{\n    procedure Modify(Reason: Text; Silent: Boolean)\n    begin\n    end;\n\n    procedure Post(var Cust: Record Customer)\n    begin\n        Cust.Modify(\n    end;\n}\n";
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/shadowed.al").expect("uri");
        ws.documents
            .open(uri.clone(), SHADOWED.to_string())
            .unwrap();
        let lines: Vec<&str> = SHADOWED.lines().collect();
        let call_line = lines
            .iter()
            .position(|line| line.trim_start().starts_with("Cust.Modify("))
            .expect("call line") as u32;
        let col = lines[call_line as usize].find('(').expect("open paren") as u32 + 1;

        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: call_line,
                character: col,
            },
        );

        if let Some(result) = result {
            for signature in &result.signatures {
                assert!(
                    !signature.label.starts_with("Modify(Reason"),
                    "Cust.Modify( must not resolve to the local procedure: {}",
                    signature.label
                );
            }
        }
    }

    /// The same file, the same name, called bare: now the local procedure is
    /// the right answer.
    #[test]
    fn an_unqualified_call_still_answers_with_the_local_procedure() {
        const SHADOWED: &str = "codeunit 50100 \"Ship Mgt\"\n{\n    procedure Modify(Reason: Text; Silent: Boolean)\n    begin\n    end;\n\n    procedure Post()\n    begin\n        Modify(\n    end;\n}\n";
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/bare.al").expect("uri");
        ws.documents
            .open(uri.clone(), SHADOWED.to_string())
            .unwrap();
        let lines: Vec<&str> = SHADOWED.lines().collect();
        let call_line = lines
            .iter()
            .position(|line| line.trim_start() == "Modify(")
            .expect("call line") as u32;
        let col = lines[call_line as usize].find('(').expect("open paren") as u32 + 1;

        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: call_line,
                character: col,
            },
        )
        .expect("the unqualified form resolves in the current file");
        assert!(
            result.signatures[0].label.starts_with("Modify(Reason"),
            "label = {}",
            result.signatures[0].label
        );
    }

    #[test]
    fn has_receiver_reads_the_qualified_form() {
        let has_receiver = |prefix| {
            al_syntax::context::call_site(prefix)
                .and_then(|call| receiver_from_prefix(&call))
                .is_some()
        };
        assert!(has_receiver("        Cust.Modify("));
        assert!(has_receiver("        SalesHeader.Insert("));
        assert!(!has_receiver("        Modify("));
        assert!(!has_receiver("        Modify(100, "));
        assert!(!has_receiver("        "));
    }

    fn record_builtin() -> Vec<al_semantic::BuiltinType> {
        vec![
            al_semantic::BuiltinType {
                name: "Record".to_string(),
                methods: vec![al_semantic::BuiltinMethod {
                    is_static: false,
                    on_prem_only: false,
                    deprecated_since: None,
                    name: "Modify".to_string(),
                    parameters: vec![],
                    return_type: Some("Boolean".to_string()),
                    documentation: String::new(),
                }],
                enum_values: Vec::new(),
            },
            al_semantic::BuiltinType {
                name: "Codeunit".to_string(),
                methods: vec![al_semantic::BuiltinMethod {
                    is_static: false,
                    on_prem_only: false,
                    deprecated_since: None,
                    name: "Modify".to_string(),
                    parameters: vec![],
                    return_type: None,
                    documentation: String::new(),
                }],
                enum_values: Vec::new(),
            },
        ]
    }

    /// A bare `Modify(` inside a table is `Rec.Modify(`.
    #[test]
    fn a_bare_call_in_a_table_resolves_to_the_implicit_rec_method() {
        let src = "table 50100 \"Ship Log\"\n{\n    fields { field(1; \"No.\"; Code[20]) { } }\n\n    procedure Touch()\n    begin\n        Modify(\n    end;\n}\n";
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/modify.al").unwrap();
        ws.documents.open(uri.clone(), src.to_string()).unwrap();
        let result = signature_help_at(
            &ws,
            &uri,
            Position {
                line: 6,
                character: 15,
            },
            Some(&record_builtin()),
        )
        .expect("a table's own code carries an implicit Rec");
        assert_eq!(result.signatures.len(), 1);
        assert!(
            result.signatures[0].label.starts_with("Record.Modify("),
            "label = {}",
            result.signatures[0].label
        );
    }

    #[test]
    fn a_bare_call_in_a_codeunit_has_no_implicit_rec() {
        let src = "codeunit 50100 \"Ship Mgt\"\n{\n    procedure Touch()\n    begin\n        Modify(\n    end;\n}\n";
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/modify.al").unwrap();
        ws.documents.open(uri.clone(), src.to_string()).unwrap();
        assert!(signature_help_at(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 15
            },
            Some(&record_builtin()),
        )
        .is_none());
    }

    /// A `.` and `(` inside the string being typed were read as a receiver
    /// call (`3 (`), which skipped the same-file lookup.
    #[test]
    fn a_dot_and_paren_inside_the_string_argument_are_not_a_receiver() {
        let src = "codeunit 50100 X\n{\n    procedure Notify(Msg: Text)\n    begin\n    end;\n\n    procedure Run()\n    begin\n        Notify('See p. 3 (\n    end;\n}\n";
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/notify.al").expect("uri");
        ws.documents.open(uri.clone(), src.to_string()).unwrap();
        let line = src.lines().nth(8).unwrap();
        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: 8,
                character: line.len() as u32,
            },
        )
        .expect("the local Notify signature");
        assert!(result.signatures[0].label.starts_with("Notify("));
        assert_eq!(result.active_parameter, Some(0));
    }

    #[test]
    fn signature_help_local_procedure_happy_path() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/sig.al").expect("uri");
        ws.documents.open(uri.clone(), SRC.to_string()).unwrap();
        let lines: Vec<&str> = SRC.lines().collect();
        let call_line = lines
            .iter()
            .position(|l| l.trim_start().starts_with("Compute("))
            .expect("call line present") as u32;
        let col = lines[call_line as usize].find('(').expect("open paren") as u32 + 1;

        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: call_line,
                character: col,
            },
        )
        .expect("expected signature help for local procedure");

        assert_eq!(result.signatures.len(), 1);
        let sig = &result.signatures[0];
        assert!(sig.label.starts_with("Compute("), "label = {}", sig.label);
        assert_eq!(sig.parameters.len(), 2, "params = {:?}", sig.parameters);
        assert_eq!(sig.parameters[0].label, "Amount: Decimal");
        assert_eq!(sig.parameters[1].label, "Factor: Integer");
        assert_eq!(result.active_parameter, Some(0));
        assert_eq!(result.active_signature, Some(0));
    }

    #[test]
    fn signature_help_tracks_active_parameter_after_comma() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/sig2.al").expect("uri");
        let src = "codeunit 50100 \"Sig CU\"\n{\n    procedure Compute(Amount: Decimal; Factor: Integer): Decimal\n    begin\n    end;\n\n    procedure Run()\n    begin\n        Compute(100,\n    end;\n}\n";
        ws.documents.open(uri.clone(), src.to_string()).unwrap();
        let lines: Vec<&str> = src.lines().collect();
        let call_line = lines
            .iter()
            .position(|l| l.trim_start().starts_with("Compute(100,"))
            .expect("call line") as u32;
        // Cursor at end of `        Compute(100,`
        let col = lines[call_line as usize].chars().count() as u32;

        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: call_line,
                character: col,
            },
        )
        .expect("expected signature help");

        assert_eq!(
            result.active_parameter,
            Some(1),
            "one comma typed => second parameter active"
        );
    }

    #[test]
    fn signature_help_unknown_document_returns_none() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/missing.al").expect("uri");
        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: 0,
                character: 0,
            },
        );
        assert!(result.is_none(), "no document => None");
    }

    #[test]
    fn signature_help_not_in_call_context_returns_none() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/nocall.al").expect("uri");
        ws.documents.open(uri.clone(), SRC.to_string()).unwrap();
        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: 0,
                character: 0,
            },
        );
        assert!(result.is_none(), "not in a call => None");
    }

    #[test]
    fn signature_help_unknown_function_returns_none() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/unknownfn.al").expect("uri");
        let src = "codeunit 50100 \"Sig CU\"\n{\n    procedure Run()\n    begin\n        NoSuchProcXYZ(\n    end;\n}\n";
        ws.documents.open(uri.clone(), src.to_string()).unwrap();
        let lines: Vec<&str> = src.lines().collect();
        let call_line = lines
            .iter()
            .position(|l| l.trim_start().starts_with("NoSuchProcXYZ("))
            .expect("call line") as u32;
        let col = lines[call_line as usize].find('(').expect("paren") as u32 + 1;

        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: call_line,
                character: col,
            },
        );
        assert!(
            result.is_none(),
            "unknown function with no symbol/package/builtin match => None, got {:?}",
            result.map(|r| r.signatures.len())
        );
    }

    #[test]
    fn signature_help_line_out_of_range_returns_none() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/oob.al").expect("uri");
        ws.documents.open(uri.clone(), SRC.to_string()).unwrap();
        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: 9999,
                character: 0,
            },
        );
        assert!(result.is_none(), "line past EOF => None");
    }

    #[test]
    fn signature_help_column_past_eol_clamps() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/clamp.al").expect("uri");
        ws.documents.open(uri.clone(), SRC.to_string()).unwrap();
        let lines: Vec<&str> = SRC.lines().collect();
        let call_line = lines
            .iter()
            .position(|l| l.trim_start().starts_with("Compute("))
            .expect("call line") as u32;

        let result = signature_help(
            &ws,
            &uri,
            Position {
                line: call_line,
                character: 1000,
            },
        )
        .expect("clamped cursor still resolves the Compute( call");
        assert_eq!(result.signatures.len(), 1);
        assert!(result.signatures[0].label.starts_with("Compute("));
    }
}
