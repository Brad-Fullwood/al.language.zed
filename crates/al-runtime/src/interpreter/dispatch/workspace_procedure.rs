//! Running a procedure declared in workspace AL source.
//!
//! The receiver or object name selects the file, the procedure declaration
//! node comes from the parse tree, and the body runs through `eval_stmt` on a
//! frame bound by [`super::frames`]. Recursion is capped so a cyclic call
//! graph reports an error instead of overflowing the stack.

use crate::interpreter::eval_error;
use crate::interpreter::records::{default_for_structured, interface_name};
use crate::interpreter::scope::{CallFrame, Eval, ScopeStack};
use crate::interpreter::value::{
    ErrorInfo, Value, ERROR_TYPE_CANCELLED, ERROR_TYPE_TIMEOUT, ERROR_TYPE_UNSUPPORTED,
};
use al_syntax::IdentifierText;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use super::frames::{
    bind_local_vars, bind_object_globals, bind_structured_locals, check_param_type,
    coerce_int_width, declared_text_length, default_for_declared_type, subtype_matches, ParamDecl,
    Signature,
};
use super::{DispatchCtx, MAX_RECURSION_DEPTH};

/// Look up a procedure in the workspace and execute it.
///
/// The explicit receiver wins. An unqualified call resolves only against the
/// active frame's object; searching every workspace object would make duplicate
/// procedure names execute whichever file happened to be indexed first.
///
/// When the procedure node is found:
/// - Parse parameter declarations; type-check each arg.
/// - Push a new `CallFrame`, execute the body, pop and return.
/// - Increment/decrement `ctx.recursion_depth`; error if > MAX.
pub(super) fn dispatch_workspace_procedure(
    receiver: Option<&str>,
    procedure: &str,
    args: Vec<Value>,
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    let instance = ctx.pending_instance.take();
    let subscriber = std::mem::take(&mut ctx.pending_subscriber);
    // Recursion guard. Use `>=` (not `>`) so MAX_RECURSION_DEPTH is the
    // inclusive upper bound on simultaneous frames — without this, one
    // extra frame slipped through (101 instead of the documented 100).
    if ctx.recursion_depth >= MAX_RECURSION_DEPTH {
        return crate::interpreter::unsupported_error(format!(
            "a call depth above {MAX_RECURSION_DEPTH} (at '{procedure}'). Business Central \
             runs deeper calls, so re-run this test on live BC if the recursion is genuine."
        ));
    }

    let target_object = receiver
        .map(str::to_string)
        .or_else(|| stack.top().map(|frame| frame.object.clone()));
    let candidate_paths: Vec<std::path::PathBuf> = if let Some(target_object) = &target_object {
        // A codeunit can share its name with a page or a table. The target
        // here is a codeunit in all but odd cases (table procedures are
        // dispatched before this), so a codeunit of that name comes first.
        let path = ctx
            .source
            .find_object_of_kind(target_object, &["codeunit"])
            .or_else(|| ctx.source.find_by_object_name(target_object));
        match path {
            Some(path) => vec![path],
            None => {
                return crate::interpreter::unsupported_error(format!(
                    "a call to object '{target_object}', which the workspace does not declare"
                ));
            }
        }
    } else {
        return crate::interpreter::unsupported_error(format!(
            "the call '{procedure}' outside an object (procedure not found)"
        ));
    };

    for path in &candidate_paths {
        let Some(parse) = ctx.source.cached_parse_entry(path) else {
            return crate::interpreter::unsupported_error(format!(
                "object source '{}' with no coherent cached parse",
                path.display()
            ));
        };
        let (text, tree) = &*parse;
        let source = text.as_bytes();
        // The target object's own declaration: a file may declare several
        // objects, and the procedure, its globals and the object's identity
        // all come from this one.
        let root = target_object
            .as_deref()
            .and_then(|target| object_declaration_named(tree.root_node(), source, target))
            .unwrap_or_else(|| tree.root_node());

        let Some(object_name) =
            declared_object_name(root, source).or_else(|| ctx.source.object_name(path))
        else {
            return crate::interpreter::unsupported_error(format!(
                "object source '{}' with no indexed object identity",
                path.display()
            ));
        };
        let object_procedures = procedures_of(&object_name, &parse, root, ctx);
        let candidates = object_procedures.named(procedure);
        if candidates.is_empty() {
            continue;
        }
        let (nodes, signatures): (Vec<_>, Vec<_>) = candidates
            .iter()
            .filter_map(|candidate| {
                let node = candidate.node(root)?;
                Some((node, candidate.signature(node, source)))
            })
            .unzip();
        let index = match choose_overload(&signatures, procedure, &args) {
            Ok(index) => index,
            Err(error) => return error,
        };
        let declaration = Declaration {
            node: nodes[index],
            name: procedure,
            signature: Arc::clone(&signatures[index]),
        };
        let globals = globals_for_call(
            root,
            source,
            &object_name,
            (instance, subscriber),
            stack,
            ctx,
        );
        // Each arm below has the globals on the stack before the call runs.
        let site = DeclarationSite {
            path,
            source,
            object_name: &object_name,
            globals_root: None,
            implicit_record: None,
        };
        return match globals {
            Globals::None | Globals::OnStack => {
                run_declaration(declaration, site, args, stack, ctx)
            }
            // The new instance has an id while the call runs, so an event
            // it raises can pass it as `sender`, and is dropped after.
            Globals::Fresh => {
                ctx.next_codeunit_instance += 1;
                let id = ctx.next_codeunit_instance;
                let mut frame = CallFrame::new(&object_name, "<globals>");
                bind_object_globals(root, source, &mut frame);
                frame.instance = Some(id);
                stack.push(frame);
                ctx.active_instances.insert(id);
                let result = run_declaration(declaration, site, args, stack, ctx);
                ctx.active_instances.remove(&id);
                stack.pop();
                result
            }
            // The running instance's globals move to the top for the call and
            // return to their place below it afterwards. The instance stays in
            // `active_instances` and is not stored again.
            Globals::Moved(id) => match globals_index(stack, id) {
                Some(index) => run_on_instance_globals(index, declaration, site, args, stack, ctx),
                None => run_declaration(declaration, site, args, stack, ctx),
            },
            // The instance's globals sit under the call and are kept for its
            // next call.
            Globals::Instance(id, mut frame) => {
                frame.instance = Some(id);
                stack.push(*frame);
                ctx.active_instances.insert(id);
                let result = run_declaration(declaration, site, args, stack, ctx);
                ctx.active_instances.remove(&id);
                if let Some(frame) = stack.pop() {
                    ctx.codeunit_instances.insert(id, frame);
                }
                result
            }
        };
    }

    crate::interpreter::unsupported_error(format!(
        "a call to a procedure the workspace does not declare (procedure not found: {}{})",
        receiver.map(|r| format!("{r}.")).unwrap_or_default(),
        procedure
    ))
}

/// The procedures one object declares, by lowercased name, as read from one
/// parse of its file.
pub struct ObjectProcedures {
    parse: Arc<(String, tree_sitter::Tree)>,
    by_name: HashMap<String, Vec<CachedProcedure>>,
}

/// One procedure declaration. Its node borrows the tree, so the byte range is
/// kept and the node is looked up again for each call.
struct CachedProcedure {
    range: std::ops::Range<usize>,
    signature: OnceLock<Arc<Signature>>,
}

impl CachedProcedure {
    fn node<'t>(&self, object: tree_sitter::Node<'t>) -> Option<tree_sitter::Node<'t>> {
        let mut node = object.descendant_for_byte_range(self.range.start, self.range.end)?;
        while node.kind() != "procedure_declaration" {
            node = node.parent()?;
        }
        Some(node)
    }

    fn signature(&self, node: tree_sitter::Node<'_>, source: &[u8]) -> Arc<Signature> {
        let signature = self
            .signature
            .get_or_init(|| Arc::new(Signature::of(node, source)));
        Arc::clone(signature)
    }
}

impl ObjectProcedures {
    fn read(object: tree_sitter::Node<'_>, parse: &Arc<(String, tree_sitter::Tree)>) -> Self {
        let mut by_name: HashMap<String, Vec<CachedProcedure>> = HashMap::new();
        for node in procedure_declarations(object) {
            if let Some(name) = procedure_name(node, parse.0.as_bytes()) {
                by_name
                    .entry(name.identifier_key())
                    .or_default()
                    .push(CachedProcedure {
                        range: node.byte_range(),
                        signature: OnceLock::new(),
                    });
            }
        }
        Self {
            parse: Arc::clone(parse),
            by_name,
        }
    }

    /// The overloads of `procedure`, in source order.
    fn named(&self, procedure: &str) -> &[CachedProcedure] {
        self.by_name
            .get(&procedure.identifier_key())
            .map_or(&[], Vec::as_slice)
    }
}

/// The procedures of `object`, read again when `parse` is another parse than
/// the one they were read from.
fn procedures_of(
    object_name: &str,
    parse: &Arc<(String, tree_sitter::Tree)>,
    object: tree_sitter::Node<'_>,
    ctx: &mut DispatchCtx,
) -> Arc<ObjectProcedures> {
    let key = object_name.identifier_key();
    if let Some(cached) = ctx.object_procedures.get(&key) {
        if Arc::ptr_eq(&cached.parse, parse) {
            return Arc::clone(cached);
        }
    }
    let read = Arc::new(ObjectProcedures::read(object, parse));
    ctx.object_procedures.insert(key, Arc::clone(&read));
    read
}

/// Every `procedure_declaration` under `object`, in source order.
fn procedure_declarations(object: tree_sitter::Node<'_>) -> Vec<tree_sitter::Node<'_>> {
    let mut pending = vec![object];
    let mut found = Vec::new();
    while let Some(node) = pending.pop() {
        if node.kind() == "procedure_declaration" {
            found.push(node);
            continue;
        }
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor));
    }
    found.sort_by_key(|node| node.start_byte());
    found
}

fn procedure_name(node: tree_sitter::Node<'_>, source: &[u8]) -> Option<String> {
    let name = node.child_by_field_name("name")?.utf8_text(source).ok()?;
    Some(name.unquote_identifier().into_owned())
}

/// The index among the same-named `candidates`, in source order, that a
/// call with `args` runs: its parameter count matches, `check_param_type`
/// accepts every argument, and structured parameters match their declared
/// subtypes. The most exact matches win, then the first declaration,
/// so `Amount(1)` runs `Amount(A: Integer)` over
/// `Amount(A: Decimal)`. Competing interface conversions require knowledge
/// of which interfaces each object implements. A lone candidate is returned
/// as it is, and `run_declaration` reports its mismatch.
pub(super) fn choose_overload(
    candidates: &[Arc<Signature>],
    procedure: &str,
    args: &[Value],
) -> Result<usize, Eval> {
    if candidates.len() == 1 {
        return Ok(0);
    }
    let mut chosen: Option<(usize, usize)> = None;
    let mut viable = 0;
    let mut interface_conversion = false;
    for (index, candidate) in candidates.iter().enumerate() {
        let params = &candidate.params;
        let takes = params.len() == args.len()
            && params.iter().zip(args).all(|(param, arg)| {
                check_param_type(arg, &param.type_name).is_none()
                    && subtype_matches(arg, &param.type_name)
            });
        if !takes {
            continue;
        }
        let mut exact = 0;
        for (param, arg) in params.iter().zip(args) {
            let base = param
                .type_name
                .split(|c: char| c == '[' || c.is_whitespace())
                .next()
                .unwrap_or_default();
            if base.eq_ignore_ascii_case(arg.type_name()) {
                exact += 1;
            } else if base.eq_ignore_ascii_case("interface") {
                interface_conversion = true;
            }
        }
        if exact == args.len() {
            return Ok(index);
        }
        viable += 1;
        if chosen.is_none_or(|(best, _)| exact > best) {
            chosen = Some((exact, index));
        }
    }
    if viable > 1 && interface_conversion {
        return Err(crate::interpreter::unsupported_error(format!(
            "a choice between overloads of '{procedure}' requiring an interface conversion"
        )));
    }
    chosen.map(|(_, index)| index).ok_or_else(|| {
        let types: Vec<&str> = args.iter().map(Value::type_name).collect();
        // The AL compiler refuses a call no overload takes.
        crate::interpreter::unsupported_error(format!(
            "a call no overload of '{procedure}' takes ({})",
            types.join(", ")
        ))
    })
}

/// A procedure or trigger declaration ready to run.
pub(super) struct Declaration<'t> {
    pub(super) node: tree_sitter::Node<'t>,
    pub(super) name: &'t str,
    pub(super) signature: Arc<Signature>,
}

/// Where a declaration runs: its file, its object, and the frame state the
/// object brings.
pub(super) struct DeclarationSite<'t> {
    pub(super) path: &'t std::path::Path,
    pub(super) source: &'t [u8],
    pub(super) object_name: &'t str,
    /// The object node whose globals a fresh globals frame binds, when one
    /// must be installed for this call.
    pub(super) globals_root: Option<tree_sitter::Node<'t>>,
    /// Table code runs with its record as the implicit `Rec` (and `xRec`):
    /// bare field names read and write that record.
    pub(super) implicit_record: Option<(Value, Value)>,
}

/// Bind `args` to the declaration's parameters, run its body and return what
/// it yields. `ctx.var_writebacks` carries the final values of `var`
/// parameters.
///
/// A `[TryFunction]` returns true when its body completes. Where its value is
/// used, an AL error inside it is caught: the call returns false and the error
/// becomes the last error. Database writes made before the error stay, `var`
/// parameters keep what was assigned, and a call that succeeds leaves the last
/// error as it was (checks-A5.md round 4, D1). As a statement, or where the
/// call position is not known, the error reaches the caller. Timeout, cancel
/// and local runtime gap errors are never caught.
pub(super) fn run_declaration(
    declaration: Declaration<'_>,
    site: DeclarationSite<'_>,
    args: Vec<Value>,
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    let statement = ctx.pending_call_statement.take();
    if !super::events::is_try_function(declaration.node, site.source) {
        return run_declaration_body(declaration, site, args, stack, ctx);
    }
    match run_declaration_body(declaration, site, args, stack, ctx) {
        Eval::Normal(_) => Eval::Normal(Value::Boolean(true)),
        Eval::Error(error) if statement == Some(false) && try_catches(&error) => {
            ctx.last_error = Some(error);
            Eval::Normal(Value::Boolean(false))
        }
        other => other,
    }
}

/// Whether a try method whose value is used catches `error`: timeout, cancel
/// and local runtime gap errors always reach the caller.
pub(crate) fn try_catches(error: &crate::interpreter::value::ErrorInfo) -> bool {
    !matches!(
        error.error_type.as_deref(),
        Some(ERROR_TYPE_TIMEOUT | ERROR_TYPE_CANCELLED | ERROR_TYPE_UNSUPPORTED)
    )
}

/// Whether a call of `procedure` on `receiver` (or on the calling object when
/// `receiver` is `None`) runs a `[TryFunction]`: the target object declares
/// the name and every declaration of it is a try method. The arguments are
/// not known yet, so an overload is not chosen.
pub(crate) fn calls_try_function(
    receiver: Option<&str>,
    procedure: &str,
    stack: &ScopeStack,
    ctx: &DispatchCtx,
) -> bool {
    let Some(target_object) = receiver
        .map(str::to_string)
        .or_else(|| stack.top().map(|frame| frame.object.clone()))
    else {
        return false;
    };
    let Some(path) = ctx
        .source
        .find_object_of_kind(&target_object, &["codeunit"])
        .or_else(|| ctx.source.find_by_object_name(&target_object))
    else {
        return false;
    };
    let Some(parse) = ctx.source.cached_parse_entry(&path) else {
        return false;
    };
    let (text, tree) = &*parse;
    let source = text.as_bytes();
    let root = object_declaration_named(tree.root_node(), source, &target_object)
        .unwrap_or_else(|| tree.root_node());
    let mut named = procedure_declarations(root)
        .into_iter()
        .filter(|node| {
            procedure_name(*node, source).is_some_and(|name| name.is_identifier(procedure))
        })
        .peekable();
    named.peek().is_some() && named.all(|node| super::events::is_try_function(node, source))
}

/// Whether the object whose code runs declares a procedure `name`. Such a
/// procedure comes before a builtin or record method of that name, whatever
/// its parameters are.
pub(crate) fn declares_procedure(name: &str, stack: &ScopeStack, ctx: &mut DispatchCtx) -> bool {
    let Some(frame) = stack.top() else {
        return false;
    };
    if frame.implicit_record {
        return super::table_code::declares(
            ctx,
            &frame.object,
            super::table_code::TableCode::Procedure(name),
        );
    }
    let object = frame.object.clone();
    let Some(parse) = ctx
        .source
        .find_object_of_kind(&object, &["codeunit"])
        .or_else(|| ctx.source.find_by_object_name(&object))
        .and_then(|path| ctx.source.cached_parse_entry(&path))
    else {
        return false;
    };
    let (text, tree) = &*parse;
    let root = object_declaration_named(tree.root_node(), text.as_bytes(), &object)
        .unwrap_or_else(|| tree.root_node());
    !procedures_of(&object, &parse, root, ctx)
        .named(name)
        .is_empty()
}

fn run_declaration_body(
    declaration: Declaration<'_>,
    site: DeclarationSite<'_>,
    args: Vec<Value>,
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    let Declaration {
        node: proc_node,
        name: procedure,
        signature,
    } = declaration;
    let Signature {
        params,
        return_decl,
    } = &*signature;
    let DeclarationSite {
        path,
        source,
        object_name,
        globals_root,
        implicit_record,
    } = site;

    if args.len() != params.len() {
        // The AL compiler refuses a call with another argument count.
        return crate::interpreter::unsupported_error(format!(
            "a call to procedure '{}', which expects {} argument(s), with {}",
            procedure,
            params.len(),
            args.len()
        ));
    }

    for (i, param) in params.iter().enumerate() {
        let arg = &args[i];
        if let Some(err) = check_param_type(arg, &param.type_name) {
            return Eval::Error(ErrorInfo {
                message: format!("type mismatch for parameter '{}': {}", param.name, err),
                error_type: None,
                source: None,
                code: None,
            });
        }
    }

    // NB: cursor must outlive the iterator, so we use an explicit loop.
    let body_node = {
        let mut cursor = proc_node.walk();
        let mut found_body = None;
        for child in proc_node.named_children(&mut cursor) {
            if child.kind() == "begin_end_block" || child.kind() == "statement_list" {
                found_body = Some(child);
                break;
            }
        }
        found_body
    };

    let Some(body) = body_node else {
        return eval_error(format!("procedure '{}' has no body", procedure));
    };

    let mut frame = CallFrame::new(object_name, procedure);
    // The frame takes the arguments, so a text passed by value is held once.
    for (param, mut val) in params.iter().zip(args) {
        // A by-value record parameter is the callee's own copy: BC gives
        // it the caller's buffer but its own filters/cursor. `RecordValue`
        // is `Clone` and carries the caller's view `handle`, so keeping it
        // would alias the caller's view and let the callee's SetRange/Next
        // corrupt the caller's filters. Fork a fresh view seeded with the
        // caller's buffer instead; `var` parameters keep the shared handle
        // (by-reference semantics).
        if !param.is_var {
            if let Value::Record(rv) = &mut val {
                crate::interpreter::records::fork_record_for_by_value(ctx, rv);
            }
        }
        // Coerce an integer argument to the parameter's declared width so a
        // `BigInteger` parameter keeps i64 semantics even when passed a small
        // Integer literal and vice versa, matching BC's fixed parameter types.
        let mut val = coerce_int_width(val, &param.type_name);
        // An `Interface` parameter holds the codeunit passed to it. An enum
        // value that implements the interface is valid AL and is not run
        // locally.
        if let Err(kind) = val.bind_interface(interface_name(&param.type_name)) {
            return crate::interpreter::unsupported_error(format!(
                "the {kind} argument of '{procedure}' for the interface parameter '{}'",
                param.name
            ));
        }
        let val = if param.is_var {
            val
        } else {
            match coerce_declared_value(&param.type_name, val) {
                Ok(val) => val,
                Err(message) => return eval_error(message),
            }
        };
        frame.bind(&param.name, val);
        if let Some(length) = declared_text_length(&param.type_name) {
            frame.bind_declared_text_length(&param.name, length);
        }
    }
    // A named return value (`procedure F() Result: Integer`) is an ordinary
    // local initialised to the return type's default. It is what the call
    // yields when the body falls off the end or runs a bare `exit`.
    // An `Interface` return type starts as an interface that holds no
    // codeunit, so a named return variable is an interface variable.
    let return_default = return_decl
        .as_ref()
        .and_then(|r| {
            default_for_declared_type(&r.type_name).or_else(|| {
                default_for_structured(&r.type_name)
                    .filter(|slot| matches!(slot, Value::Codeunit { .. }))
            })
        })
        .unwrap_or(Value::Empty);
    let returned_interface = return_default.declared_interface().cloned();
    if let Some(r) = return_decl {
        if let Some(name) = &r.name {
            frame.bind(name, return_default.clone());
            if let Some(length) = declared_text_length(&r.type_name) {
                frame.bind_declared_text_length(name, length);
            }
        }
    }
    // Bind the procedure's local `var` section to default values so a
    // variable can be read before its first assignment. Handles
    // multi-name declarations (`A, B, C : Integer;`) — every name on the
    // line gets its own default-initialised slot. Scalar and simple types;
    // complex types are skipped here.
    bind_local_vars(proc_node, source, &mut frame);
    // Then pre-bind structured local variables (`Record`/`Codeunit`/
    // `List of [T]`) to their handle defaults so member calls / field
    // access resolution, complementing bind_local_vars.
    bind_structured_locals(proc_node, source, &mut frame);
    if let Some((rec, x_rec)) = implicit_record {
        frame.bind("Rec", rec);
        frame.bind("xRec", x_rec);
        frame.implicit_record = true;
    }
    // The parameters and locals count toward the test's held bytes until
    // the frame drops.
    if let Err(message) = frame.check_held_bytes(&format!("The call to '{procedure}'")) {
        return eval_error(message);
    }

    ctx.recursion_depth += 1;
    if let Some(root) = globals_root {
        let mut globals = CallFrame::new(object_name, "<globals>");
        bind_object_globals(root, source, &mut globals);
        stack.push(globals);
    }
    stack.push(frame);
    // Attribute this procedure's statements to the file
    // it is defined in (which may differ from the caller's file), then
    // restore the caller's file when the call returns.
    let cov_prev_file = ctx.cov_enter_file(&path.to_string_lossy());
    let mut result = crate::interpreter::eval_stmt::eval_stmt(body, source, stack, ctx);
    ctx.cov_restore_file(cov_prev_file);
    // Calling an event publisher raises its event: every subscriber runs
    // with the publisher's arguments, and `var` parameters take the values
    // they leave.
    if !matches!(result, Eval::Error(_)) && super::events::is_publisher(proc_node, source) {
        if let Err(error) = raise_published_event(
            proc_node,
            source,
            object_name,
            procedure,
            params,
            stack,
            ctx,
        ) {
            result = error;
        }
    }
    ctx.recursion_depth -= 1;

    // Record final values of `var` (by-reference) parameters so the caller
    // can write them back into its own argument variables. Read from
    // the still-live callee frame before it is dropped. Nested calls during
    // the body already cleared/consumed the channel via their own
    // `dispatch_call`, so populating it here (after the body) is safe.
    ctx.var_writebacks.clear();
    for (i, param) in params.iter().enumerate() {
        if param.is_var {
            if let Some(val) = stack.top().and_then(|f| f.get(&param.name)).cloned() {
                ctx.var_writebacks.push((i, val));
            }
        }
    }
    // The value a fall-through or a bare `exit` yields: the named return
    // variable if the declaration has one, otherwise the return type's
    // default. Read before the frame is dropped.
    let fallthrough_value = match return_decl.as_ref().and_then(|r| r.name.as_deref()) {
        Some(name) => stack
            .top()
            .and_then(|f| f.get(name))
            .cloned()
            .unwrap_or(return_default),
        None => return_default,
    };
    stack.pop();
    if globals_root.is_some() {
        stack.pop();
    }

    // Unwrap Exit into Normal (exit only unwinds the current procedure).
    // A break/continue that reached here escaped all loops — a runtime
    // error in AL, not silent success.
    //
    // A body that ends without `exit` does not return its last statement's
    // value: BC gives the caller the return type's default, so a Boolean
    // function whose last statement is `Rec.Insert()` returns false.
    let return_type = return_decl.as_ref().map_or("", |r| r.type_name.as_str());
    let value = match result {
        Eval::Exit(Value::Empty) | Eval::Normal(_) => fallthrough_value,
        Eval::Exit(mut v) => {
            if let Err(kind) = v.bind_interface(returned_interface) {
                return crate::interpreter::unsupported_error(format!(
                    "the {kind} value '{procedure}' returns as an interface"
                ));
            }
            v
        }
        Eval::Break => return eval_error("break statement not inside a loop"),
        Eval::Continue => return eval_error("continue statement not inside a loop"),
        other => return other,
    };
    match coerce_declared_value(return_type, value) {
        Ok(v) => Eval::Normal(v),
        Err(message) => eval_error(message),
    }
}

/// Promote by-value arguments before arithmetic, and honour both named
/// and explicit return types without changing intermediate expressions.
fn coerce_declared_value(type_text: &str, val: Value) -> Result<Value, String> {
    match (default_for_declared_type(type_text), val) {
        (Some(slot @ (Value::Code(_) | Value::Decimal(_))), value) => {
            Value::coerce_into_slot(&slot, value, declared_text_length(type_text))
        }
        (Some(slot @ (Value::Integer(_) | Value::BigInteger(_))), Value::Decimal(n)) => {
            // rust_decimal truncates fractional digits. Only pass whole values
            // to the usual slot conversion, which also checks the Integer range.
            if !n.fract().is_zero() {
                return Err(format!("value {n} is not a whole number"));
            }
            let whole = i64::try_from(n)
                .map_err(|_| format!("value {n} is outside the BigInteger range"))?;
            Value::coerce_into_slot(&slot, Value::BigInteger(whole), None)
        }
        (_, value) => Ok(value),
    }
}

/// Where a call finds its object's globals.
enum Globals {
    /// The object declares none.
    None,
    /// Already on the stack: a call within the running instance.
    OnStack,
    /// A new instance for this call alone: an event subscriber, or the
    /// first object of a run.
    Fresh,
    /// The stored globals of instance `id` (a codeunit variable's, or a
    /// `SingleInstance` codeunit's).
    Instance(u64, Box<CallFrame>),
    /// Instance `id` is running, but another instance's globals sit above
    /// its own on the stack. Its frame moves to the top for this call.
    Moved(u64),
}

/// Where a call of `object` finds its globals: on the instance `instance`
/// names when set, and on a new instance when `subscriber` says the call runs
/// an event subscriber, which Business Central runs "in its own codeunit
/// instance" even while another instance of its codeunit is running.
fn globals_for_call(
    object: tree_sitter::Node<'_>,
    source: &[u8],
    object_name: &str,
    (instance, subscriber): (Option<u64>, bool),
    stack: &ScopeStack,
    ctx: &mut DispatchCtx,
) -> Globals {
    if !object_has_global_declarations(object) {
        return Globals::None;
    }
    // A SingleInstance codeunit has one instance for the whole run.
    let instance = if single_instance(object, source) {
        let next = &mut ctx.next_codeunit_instance;
        Some(
            *ctx.single_instances
                .entry(object_name.identifier_key())
                .or_insert_with(|| {
                    *next += 1;
                    *next
                }),
        )
    } else {
        instance
    };
    match instance {
        // A running instance whose globals are not the innermost ones of this
        // object must move them to the top, or the call reads another instance.
        Some(id) if ctx.active_instances.contains(&id) => {
            if stack.object_instance(object_name) == Some(id) {
                Globals::OnStack
            } else {
                Globals::Moved(id)
            }
        }
        Some(id) => {
            let frame = ctx.codeunit_instances.remove(&id).unwrap_or_else(|| {
                let mut frame = CallFrame::new(object_name, "<globals>");
                bind_object_globals(object, source, &mut frame);
                frame
            });
            Globals::Instance(id, Box::new(frame))
        }
        None if !subscriber && stack.has_object_globals(object_name) => Globals::OnStack,
        None => Globals::Fresh,
    }
}

/// The index of the globals frame of instance `id`, searched from the top.
fn globals_index(stack: &mut ScopeStack, id: u64) -> Option<usize> {
    (0..stack.depth()).rev().find(|&index| {
        stack
            .frame_mut(index)
            .is_some_and(|frame| frame.is_object_globals() && frame.instance == Some(id))
    })
}

/// Runs a call with the globals frame at `index` moved to the top of the
/// stack. The frame goes back to `index` when the call returns. This mirrors
/// `run_on_active_globals` in `table_code.rs`, without the record index map.
fn run_on_instance_globals(
    index: usize,
    declaration: Declaration<'_>,
    site: DeclarationSite<'_>,
    args: Vec<Value>,
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    let Some(slot) = stack.frame_mut(index) else {
        return run_declaration(declaration, site, args, stack, ctx);
    };
    let holder = CallFrame::new(slot.object.clone(), "<globals moved to the top>");
    let frame = std::mem::replace(slot, holder);
    stack.push(frame);
    let result = run_declaration(declaration, site, args, stack, ctx);
    if let (Some(frame), Some(slot)) = (stack.pop(), stack.frame_mut(index)) {
        *slot = frame;
    }
    result
}

/// `SingleInstance = true;` on the object.
fn single_instance(object: tree_sitter::Node<'_>, source: &[u8]) -> bool {
    let Some(body) = object.child_by_field_name("body") else {
        return false;
    };
    let mut cursor = body.walk();
    let single = body.named_children(&mut cursor).any(|child| {
        child.kind() == "property_assignment"
            && child
                .utf8_text(source)
                .unwrap_or_default()
                .to_ascii_lowercase()
                .split_whitespace()
                .collect::<String>()
                .starts_with("singleinstance=true")
    });
    single
}

/// The `object_declaration` named `name` among `root`'s objects.
pub fn object_declaration_named<'t>(
    root: tree_sitter::Node<'t>,
    source: &[u8],
    name: &str,
) -> Option<tree_sitter::Node<'t>> {
    let mut cursor = root.walk();
    let found = root.named_children(&mut cursor).find(|object| {
        object.kind() == "object_declaration"
            && declared_object_name(*object, source)
                .is_some_and(|declared| declared.is_identifier(name))
    });
    found
}

/// The name an `object_declaration` declares.
fn declared_object_name(object: tree_sitter::Node<'_>, source: &[u8]) -> Option<String> {
    if object.kind() != "object_declaration" {
        return None;
    }
    object
        .child_by_field_name("name")
        .and_then(|name| name.utf8_text(source).ok())
        .map(|name| name.unquote_identifier().into_owned())
}

/// Raise the event `procedure` publishes, with the parameter values in the
/// running frame, and store what subscribers leave in its `var` parameters.
fn raise_published_event(
    proc_node: tree_sitter::Node<'_>,
    source: &[u8],
    object_name: &str,
    procedure: &str,
    params: &[ParamDecl],
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Result<(), Eval> {
    let mut object = proc_node;
    while object.kind() != "object_declaration" {
        match object.parent() {
            Some(parent) => object = parent,
            None => break,
        }
    }
    let kind = object
        .child_by_field_name("kind")
        .and_then(|kind| kind.utf8_text(source).ok())
        .unwrap_or("codeunit")
        .to_string();
    // With IncludeSender the subscriber's `sender` is the publishing
    // codeunit instance, whose globals the publisher reads, or for a table
    // procedure the record it runs on, which a `var Sender: Record "X"`
    // parameter shares.
    let sender = if !super::events::includes_sender(proc_node, source) {
        None
    } else if kind.eq_ignore_ascii_case("table") {
        stack
            .top()
            .filter(|frame| frame.implicit_record)
            .and_then(|frame| frame.get("Rec"))
            .cloned()
    } else {
        Some(Value::Codeunit {
            object_name: object_name.to_string(),
            instance: stack.object_instance(object_name),
            interface: None,
        })
    };
    let names: Vec<&str> = params.iter().map(|param| param.name.as_str()).collect();
    let mut values: Vec<Value> = params
        .iter()
        .map(|param| {
            stack
                .top()
                .and_then(|frame| frame.get(&param.name))
                .cloned()
                .unwrap_or(Value::Empty)
        })
        .collect();
    super::events::raise(
        &kind,
        object_name,
        procedure,
        "",
        &names,
        &mut values,
        sender.as_ref(),
        stack,
        ctx,
    )?;
    if let Some(frame) = stack.top_mut() {
        for (param, value) in params.iter().zip(values) {
            if param.is_var {
                frame.bind(&param.name, value);
            }
        }
    }
    Ok(())
}

/// Whether the object declares any global, a label included.
pub(super) fn object_has_global_declarations(root: tree_sitter::Node<'_>) -> bool {
    object_globals_match(root, |_| true)
}

/// Whether a declaration in the object's `var` section has a child whose kind
/// satisfies `wanted`.
fn object_globals_match(root: tree_sitter::Node<'_>, wanted: impl Fn(&str) -> bool) -> bool {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "object_var_section" {
            let mut cursor = node.walk();
            return node
                .named_children(&mut cursor)
                .filter(|child| child.kind() == "object_variable_declaration")
                .any(|declaration| {
                    let mut declaration_cursor = declaration.walk();
                    let mut children = declaration.named_children(&mut declaration_cursor);
                    children.any(|child| {
                        matches!(
                            child.kind(),
                            "regular_variable_declaration" | "label_declaration"
                        ) && wanted(child.kind())
                    })
                });
        }
        if matches!(
            node.kind(),
            "procedure_declaration" | "trigger_declaration" | "event_declaration"
        ) {
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_types::ProcedureSource;

    use crate::interpreter::dispatch::INTERP_STACK_BYTES;

    use crate::interpreter::dispatch::routing::dispatch_call;
    use crate::test_support::MockSource as Workspace;

    use crate::interpreter::dispatch::test_support::{error_of, ok, workspace_with_helper};

    #[test]
    fn workspace_dispatch_add_helper_positive() {
        let ws = workspace_with_helper();
        let mut ctx = DispatchCtx::new_pure(ws);
        let result = dispatch_call(
            Some("Helper"),
            "Add",
            vec![Value::Integer(2), Value::Integer(3)],
            &mut ctx,
        );
        assert_eq!(
            ok(result),
            Value::Integer(5),
            "Helper.Add(2, 3) should return 5"
        );
    }

    #[test]
    fn a_called_object_is_read_once_until_its_source_changes() {
        let ws = workspace_with_helper();
        let mut ctx = DispatchCtx::new_pure(ws.clone());
        let add = |ctx: &mut DispatchCtx| {
            dispatch_call(
                Some("Helper"),
                "Add",
                vec![Value::Integer(2), Value::Integer(3)],
                ctx,
            )
        };
        assert_eq!(ok(add(&mut ctx)), Value::Integer(5));
        let first = Arc::clone(&ctx.object_procedures["helper"]);
        assert_eq!(ok(add(&mut ctx)), Value::Integer(5));
        assert!(Arc::ptr_eq(&first, &ctx.object_procedures["helper"]));

        // Longer text before the procedure and another parameter type, so both
        // the place and the signature read earlier are wrong now.
        let path = ws.find_by_object_name("Helper").expect("indexed");
        ws.file_index.add_file(
            path.clone(),
            "codeunit 50999 Helper\n{\n    procedure Other()\n    begin\n    end;\n\n    \
             procedure Add(A: Decimal; B: Integer) Result: Integer\n    begin\n        \
             Result := A * B * 10;\n    end;\n}\n"
                .to_string(),
        );
        assert_eq!(ok(add(&mut ctx)), Value::Integer(60));

        ws.file_index
            .add_file(path, "codeunit 50999 Helper\n{\n}\n".to_string());
        assert!(error_of(add(&mut ctx))
            .message
            .contains("procedure not found: Helper.Add"));
    }

    #[test]
    fn falling_off_the_end_returns_the_declared_types_default() {
        let ws = Arc::new(Workspace::new());
        ws.file_index.add_file(
            std::path::PathBuf::from("/test/FallThrough.al"),
            r#"codeunit 50997 "Fall Through"
{
    procedure LastStatementIsTrue(): Boolean
    var
        b: Boolean;
    begin
        b := true;
        b := b;
    end;

    procedure LastStatementIsAnAssignment(): Integer
    var
        n: Integer;
    begin
        n := 7;
    end;

    procedure NamedResult() Result: Integer
    begin
        Result := 42;
    end;

    procedure NamedResultNeverAssigned() Result: Text
    var
        n: Integer;
    begin
        n := 1;
    end;

    procedure BareExitKeepsTheNamedResult() Result: Integer
    begin
        Result := 9;
        exit;
    end;

    procedure BareExitWithNoReturnType()
    begin
        exit;
    end;

    procedure ExitWinsOverTheNamedResult() Result: Integer
    begin
        Result := 9;
        exit(3);
    end;
}"#
            .to_string(),
        );
        let mut ctx = DispatchCtx::new_pure(ws);
        let call = |ctx: &mut DispatchCtx, name: &str| {
            ok(dispatch_call(Some("Fall Through"), name, vec![], ctx))
        };

        assert_eq!(
            call(&mut ctx, "LastStatementIsTrue"),
            Value::Boolean(false),
            "a Boolean function that falls off the end returns false, not its last statement"
        );
        assert_eq!(
            call(&mut ctx, "LastStatementIsAnAssignment"),
            Value::Integer(0)
        );
        assert_eq!(call(&mut ctx, "NamedResult"), Value::Integer(42));
        assert_eq!(
            call(&mut ctx, "NamedResultNeverAssigned"),
            Value::Text(String::new())
        );
        assert_eq!(
            call(&mut ctx, "BareExitKeepsTheNamedResult"),
            Value::Integer(9)
        );
        assert_eq!(call(&mut ctx, "BareExitWithNoReturnType"), Value::Empty);
        assert_eq!(
            call(&mut ctx, "ExitWinsOverTheNamedResult"),
            Value::Integer(3)
        );
    }

    #[test]
    fn workspace_dispatch_unknown_procedure_not_found_negative() {
        let ws = workspace_with_helper();
        let mut ctx = DispatchCtx::new_pure(ws);
        let result = dispatch_call(Some("Helper"), "NoSuchProc", vec![], &mut ctx);
        let e = error_of(result);
        assert!(
            e.message.contains("not found"),
            "expected 'not found' in error message, got: {}",
            e.message
        );
    }

    #[test]
    fn workspace_dispatch_type_mismatch_negative() {
        let ws = workspace_with_helper();
        let mut ctx = DispatchCtx::new_pure(ws);
        let result = dispatch_call(
            Some("Helper"),
            "Add",
            vec![Value::Text("hello".into()), Value::Integer(3)],
            &mut ctx,
        );
        let e = error_of(result);
        assert!(
            e.message.to_lowercase().contains("type"),
            "expected 'type' in error message, got: {}",
            e.message
        );
    }

    #[test]
    fn workspace_dispatch_rejects_wrong_argument_count() {
        let ws = workspace_with_helper();
        let mut ctx = DispatchCtx::new_pure(ws);

        let missing = dispatch_call(Some("Helper"), "Add", vec![Value::Integer(2)], &mut ctx);
        assert!(error_of(missing)
            .message
            .contains("expects 2 argument(s), with 1"));

        let extra = dispatch_call(
            Some("Helper"),
            "Add",
            vec![Value::Integer(2), Value::Integer(3), Value::Integer(4)],
            &mut ctx,
        );
        assert!(error_of(extra)
            .message
            .contains("expects 2 argument(s), with 3"));
    }

    #[test]
    fn workspace_dispatch_deep_recursion_negative() {
        // Run on a thread with an explicit large stack so this verifies the
        // interpreter's own depth guard, not the runner's thread-stack size
        // (CI test threads default to 2 MiB and debug frames vary by
        // toolchain).
        std::thread::Builder::new()
            .stack_size(INTERP_STACK_BYTES)
            .spawn(|| {
                let ws = workspace_with_helper();
                let mut ctx = DispatchCtx::new_pure(ws);
                let result = dispatch_call(Some("Helper"), "Forever", vec![], &mut ctx);
                let e = error_of(result);
                assert!(
                    e.message.contains("a call depth above"),
                    "expected the message to name the runner limit, got: {}",
                    e.message
                );
                assert_eq!(
                    e.error_type.as_deref(),
                    Some(crate::interpreter::value::ERROR_TYPE_UNSUPPORTED)
                );
            })
            .expect("spawn recursion test thread")
            .join()
            .expect("recursion test thread panicked");
    }

    #[test]
    fn recursion_over_a_data_hierarchy_completes() {
        // A BOM explosion or a chart-of-accounts total recurses once per row.
        // 200 frames is ordinary for that shape and used to fail locally with
        // "recursion depth exceeded" while passing on BC.
        std::thread::Builder::new()
            .stack_size(INTERP_STACK_BYTES)
            .spawn(|| {
                let ws = Arc::new(Workspace::new());
                ws.file_index.add_file(
                    std::path::PathBuf::from("/test/Depth.al"),
                    r#"codeunit 50996 "Depth"
{
    procedure Walk(n: Integer): Integer
    begin
        if n <= 0 then
            exit(0);
        exit(1 + Walk(n - 1));
    end;
}"#
                    .to_string(),
                );
                let mut ctx = DispatchCtx::new_pure(ws);
                let result =
                    dispatch_call(Some("Depth"), "Walk", vec![Value::Integer(200)], &mut ctx);
                assert_eq!(ok(result), Value::Integer(200));
            })
            .expect("spawn deep recursion test thread")
            .join()
            .expect("deep recursion test thread panicked");
    }

    #[test]
    fn same_codeunit_instances_keep_their_globals() {
        // A and B are two instances of one codeunit. A's call runs B, and B
        // calls back into A while A is still running. A must read its own X
        // (1), not the X of B, whose globals sit above A's on the stack (2).
        let counter = r#"codeunit 50990 "Peer Counter"
{
    var
        X: Integer;
        Peer: Codeunit "Peer Counter";

    procedure SetX(V: Integer)
    begin
        X := V;
    end;

    procedure ReadX(): Integer
    begin
        exit(X);
    end;

    procedure SetPeer(P: Codeunit "Peer Counter")
    begin
        Peer := P;
    end;

    procedure ReadPeerX(): Integer
    begin
        exit(Peer.ReadX());
    end;

    procedure CallPeerThenReadX(Other: Codeunit "Peer Counter"): Integer
    begin
        exit(Other.ReadPeerX());
    end;
}
"#;
        let driver = r#"codeunit 50991 "Peer Driver"
{
    procedure Run(): Integer
    var
        A: Codeunit "Peer Counter";
        B: Codeunit "Peer Counter";
    begin
        A.SetX(1);
        B.SetX(2);
        B.SetPeer(A);
        exit(A.CallPeerThenReadX(B));
    end;
}
"#;
        let ws = Arc::new(Workspace::new());
        ws.file_index.add_file(
            std::path::PathBuf::from("/test/PeerCounter.al"),
            counter.to_string(),
        );
        ws.file_index.add_file(
            std::path::PathBuf::from("/test/PeerDriver.al"),
            driver.to_string(),
        );
        let mut ctx = DispatchCtx::new_pure(ws);
        let result = dispatch_call(Some("Peer Driver"), "Run", vec![], &mut ctx);
        assert_eq!(
            ok(result),
            Value::Integer(1),
            "the callback into instance A must read A's X, not B's"
        );
    }

    #[test]
    fn whole_decimal_results_respect_the_declared_integer_width() {
        let convert =
            |ty: &str, n: &str| coerce_declared_value(ty, Value::Decimal(n.parse().unwrap()));
        assert_eq!(convert("Integer", "-60.00").unwrap(), Value::Integer(-60));
        assert_eq!(
            convert("Integer", "2147483647").unwrap(),
            Value::Integer(i32::MAX.into())
        );
        assert!(convert("Integer", "2147483648").is_err());
        assert_eq!(
            convert("BigInteger", "2147483648").unwrap(),
            Value::BigInteger(2147483648)
        );
        assert!(convert("BigInteger", "9223372036854775808").is_err());
        assert!(convert("Integer", "-2.5").is_err());
        assert!(convert("BigInteger", "0.00001").is_err());
    }

    #[test]
    fn decimal_parameters_widen_before_arithmetic_and_keep_decimal_results() {
        let ws = Arc::new(Workspace::new());
        ws.file_index.add_file(
            std::path::PathBuf::from("/test/Pricing.al"),
            r#"codeunit 50993 Pricing {
                procedure Net(Quantity: Decimal; Price: Decimal): Decimal
                begin
                    exit(Quantity * Price);
                end;
                procedure Whole(): Decimal
                begin
                    exit(42);
                end;
            }"#
            .into(),
        );
        let mut ctx = DispatchCtx::new_pure(ws);
        for (procedure, args, expected) in [
            ("Net", vec![Value::Integer(50_000); 2], 2_500_000_000i128),
            (
                "Net",
                vec![Value::BigInteger(i64::MAX), Value::Integer(2)],
                i128::from(i64::MAX) * 2,
            ),
            ("Whole", vec![], 42),
        ] {
            let result = ok(dispatch_call(Some("Pricing"), procedure, args, &mut ctx));
            let Value::Decimal(amount) = result else {
                panic!("expected a Decimal result, got {result:?}");
            };
            assert_eq!(amount.to_string(), expected.to_string());
        }
    }

    #[test]
    fn code_parameter_is_upper_cased() {
        // A by-value Code[20] parameter and return value take the same
        // conversion as a local `:=`: trimmed and upper-cased.
        let ws = Arc::new(Workspace::new());
        ws.file_index.add_file(
            std::path::PathBuf::from("/test/CodeUpper.al"),
            r#"codeunit 50992 "Code Upper"
{
    procedure Up(C: Code[20]): Code[20]
    begin
        exit(C);
    end;

    procedure CallUp(): Code[20]
    begin
        exit(Up('abc'));
    end;

    procedure Literal(): Code[20]
    begin
        exit('abc');
    end;
}
"#
            .to_string(),
        );
        let mut ctx = DispatchCtx::new_pure(ws);
        assert_eq!(
            ok(dispatch_call(
                Some("Code Upper"),
                "CallUp",
                vec![],
                &mut ctx
            )),
            Value::Code("ABC".to_string()),
            "Up('abc') must pass 'ABC' into the Code[20] parameter"
        );
        assert_eq!(
            ok(dispatch_call(
                Some("Code Upper"),
                "Literal",
                vec![],
                &mut ctx
            )),
            Value::Code("ABC".to_string()),
            "exit('abc') in a Code[20] procedure must return 'ABC'"
        );
    }
}
