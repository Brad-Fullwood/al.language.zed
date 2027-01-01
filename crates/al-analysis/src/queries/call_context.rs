//! Call arguments and signature help share one snapshot of an editor buffer.
//! Text under or after the cursor must not disambiguate a partial value.

use std::cell::{Cell, OnceCell};
use std::ops::Range;
use std::sync::Arc;

use al_emit::type_text::{ConversionContext, TypeShape, TypeSubject};
use al_syntax::{context::CallSite, IdentifierText, SyntaxDocumentSymbol, TypeResolver};
use al_workspace::Workspace;
use tree_sitter::{Node, Tree};
use url::Url;

use super::signature::{SignatureInfo, SignatureParameterInfo};
use super::Position;
use crate::resolution;

pub(crate) struct CallContext<'a> {
    pub workspace: &'a Workspace,
    pub uri: &'a Url,
    pub text: &'a str,
    pub tree: &'a Tree,
    pub position: Position,
    pub resolver: TypeResolver<'a>,
    target: OnceCell<al_types::app_json::Target>,
    symbols: OnceCell<Arc<Vec<SyntaxDocumentSymbol>>>,
}

// The grammar assigns the "argument" field only to expressions. Named
// extras such as comments must never consume a parameter or affect arity.
pub(super) fn argument_expressions<'tree: 'cursor, 'cursor>(
    arg_list: tree_sitter::Node<'tree>,
    cursor: &'cursor mut tree_sitter::TreeCursor<'tree>,
) -> impl Iterator<Item = tree_sitter::Node<'tree>> + 'cursor {
    let list = arg_list
        .named_children(&mut arg_list.walk())
        .find(|child| child.kind() == "expression_list")
        .unwrap_or(arg_list);
    list.children_by_field_name("argument", cursor)
}

/// The part of an argument or assignment that a completion will replace.
/// Tree-sitter alone cannot identify it after selection deletion (for
/// example `Route(this. /* note */ (), Due)`). Use the editor's identifier
/// boundaries so both menus and signatures see the same untouched suffix.
pub(super) struct ValueEdit<'a> {
    pub before: &'a str,
    pub arguments: Option<Vec<Range<usize>>>,
    after: &'a str,
}

impl<'a> ValueEdit<'a> {
    pub fn at(text: &'a str, caret: usize) -> Option<Self> {
        use al_syntax::context::{after_trivia, completion_identifier};

        let column = text.get(..caret)?.rsplit('\n').next()?.len();
        let start = caret - column;
        let rest = &text[start..];
        let name = completion_identifier(rest.split(['\r', '\n']).next()?, column)?;
        let mut suffix = &rest[name.range.end..];
        let mut after = after_trivia(suffix);
        let arguments = if after.starts_with('(') {
            let (ranges, end) =
                al_syntax::context::closed_arguments(text, text.len() - after.len())?;
            suffix = &text[end..];
            after = after_trivia(suffix);
            Some(ranges)
        } else {
            None
        };
        if !after.is_empty() && !after.starts_with([')', ',', ';']) {
            // An unfinished call can meet the following statement or 'end'.
            // A continued expression still needs its own operand context.
            if !suffix[..suffix.len() - after.len()].contains('\n') {
                return None;
            }
            let word = after
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .next()?;
            if word.is_empty()
                || ["and", "or", "xor", "div", "mod", "in", "is", "as"]
                    .iter()
                    .any(|op| word.eq_ignore_ascii_case(op))
            {
                return None;
            }
        }
        Some(Self {
            before: &text[..start + name.range.start],
            arguments,
            after,
        })
    }
}

impl<'a> CallContext<'a> {
    pub fn new(
        workspace: &'a Workspace,
        uri: &'a Url,
        text: &'a str,
        tree: &'a Tree,
        position: Position,
    ) -> Self {
        Self {
            workspace,
            uri,
            text,
            tree,
            position,
            resolver: TypeResolver::new(tree, text),
            target: OnceCell::new(),
            symbols: OnceCell::new(),
        }
    }

    /// Share scope and line caches across the calls in one immutable snapshot.
    /// A cursor repair for an unfinished call does not apply to other calls.
    pub fn use_document_symbols(&mut self) {
        self.symbols = OnceCell::from(super::source_symbols(
            self.workspace,
            self.uri,
            self.tree,
            self.text,
        ));
    }

    fn symbols(&self) -> &[SyntaxDocumentSymbol] {
        self.symbols.get_or_init(|| {
            self.recover_declarations().unwrap_or_else(|| {
                super::source_symbols(self.workspace, self.uri, self.tree, self.text)
            })
        })
    }

    pub fn target(&self) -> al_types::app_json::Target {
        *self
            .target
            .get_or_init(|| resolution::target_for(self.workspace, self.uri))
    }

    pub fn procedures(&self) -> impl Iterator<Item = &SyntaxDocumentSymbol> {
        super::local_procedures(self.symbols(), self.position)
    }

    pub(super) fn procedure_node(&self, child: &SyntaxDocumentSymbol) -> Option<Node<'_>> {
        self.resolver
            .line_index()
            .node_at_position(self.tree, child.selection_range.start)
            .and_then(|node| al_syntax::binding::outermost_name(node).parent())
    }

    /// Missing arguments or a closing paren can put the caret outside the
    /// recovered WITH body. The call name still belongs to the right scope.
    pub(super) fn call_node(&self, call: &CallSite<'_>) -> Option<Node<'_>> {
        let start = self.text.len() - self.text[call.before_name.len()..].trim_start().len();
        self.tree
            .root_node()
            .descendant_for_byte_range(start, start + call.name.len())
    }

    /// TypeShape keeps short and qualified names distinct without an index.
    /// Expand the short name only when the source makes its owner clear.
    pub fn qualify_subject(&self, ty: &mut TypeShape) {
        let Some(TypeSubject::Name(parts)) = &ty.subject else {
            return;
        };
        let [name] = parts.as_slice() else { return };
        let Some(namespace) = resolution::workspace_objects::object_namespace(
            self.workspace,
            self.symbols(),
            name,
            ty.keyword(),
        ) else {
            return;
        };
        ty.subject = Some(TypeSubject::Name(
            namespace
                .split('.')
                .map(str::to_owned)
                .chain(std::iter::once(name.clone()))
                .collect(),
        ));
    }

    fn caret_byte(&self) -> Option<usize> {
        let lines = self.resolver.line_index();
        let row = self.position.line as usize;
        let line = lines.line(row).trim_end_matches('\r');
        Some(
            lines.line_start(row)?
                + al_syntax::utf16_col_to_byte_offset(line, self.position.character as usize),
        )
    }

    /// For an incomplete call just before 'end;', tree-sitter can treat
    /// 'end' as the final argument and swallow every following procedure.
    /// Close only that call in a private incremental parse. All argument
    /// ranges, variables and edits still refer to the unmodified document.
    fn recover_declarations(&self) -> Option<Arc<Vec<SyntaxDocumentSymbol>>> {
        let root = self.tree.root_node();
        if !root.has_error() {
            return None;
        }
        let at = self.caret_byte()?;
        let node = root.descendant_for_byte_range(at, at)?;
        let args = std::iter::successors(Some(node), |n| n.parent())
            .find(|n| n.kind() == "argument_list")?;
        let close = args.child(args.child_count().checked_sub(1)?)?;
        if !close.is_missing() || close.kind() != ")" {
            return None;
        }
        let expressions = close.prev_named_sibling()?;
        let last = expressions.named_child(expressions.named_child_count().checked_sub(1)?)?;
        if last.start_byte() < at
            || last.kind() != "expression"
            || !last
                .utf8_text(self.text.as_bytes())
                .ok()?
                .eq_ignore_ascii_case("end")
        {
            return None;
        }
        let mut repaired = self.text.to_owned();
        repaired.insert_str(last.start_byte(), "); ");
        let tree = al_syntax::AlParser::parse_editor_tree(
            &repaired,
            &self.workspace.documents.preprocessor_symbols(self.uri),
            Some((self.text, self.tree.clone())),
        );
        Some(Arc::new(al_syntax::extract_document_symbols(
            &tree, &repaired,
        )))
    }

    /// The first match is the preferred signature. Keep the other viable
    /// conversions for completion: a later argument may still decide the call.
    pub fn matching_signatures(
        &self,
        call: &CallSite<'_>,
        signatures: &[SignatureInfo],
    ) -> Vec<usize> {
        let candidates = Self::candidates_at(signatures, call.previous_arguments.len());
        // A later, already filled argument is useful when replacing an
        // earlier one. A fresh call (including Zed's auto-paired ')') has
        // no such evidence, so keep all viable overloads open.
        if candidates.len() > 1 {
            if let Some(ranges) = self.other_arguments(call) {
                let closed: Vec<_> = candidates
                    .iter()
                    .copied()
                    .filter(|&i| signatures[i].accepts_arity(ranges.len()))
                    .collect();
                let matches = self.compatible_signatures(&ranges, signatures, &closed);
                if !matches.is_empty() {
                    return matches.into_iter().map(|(i, _)| i).collect();
                }
            }
        }
        self.rank_arguments(&call.previous_arguments, signatures, candidates)
    }

    fn candidates_at(signatures: &[SignatureInfo], active: usize) -> Vec<usize> {
        signatures
            .iter()
            .enumerate()
            .filter_map(|(i, sig)| sig.parameter_at(active).map(|_| i))
            .collect()
    }

    fn argument_list_at(&self, byte: usize) -> Option<Node<'_>> {
        if byte >= self.text.len() {
            return None;
        }
        let node = self
            .tree
            .root_node()
            .named_descendant_for_byte_range(byte, byte + 1)?;
        std::iter::successors(Some(node), |node| node.parent())
            .find(|n| n.kind() == "argument_list")
    }

    /// Recover the other slots of a closed call while an earlier value is
    /// being replaced. Tree-sitter may wrap either comma of `Foo(a, , b)` in an
    /// ERROR node. Check against the existing AL scanner before trusting
    /// the recovered suffix, so a second gap cannot shift its positions.
    pub(super) fn other_arguments(&self, call: &CallSite<'_>) -> Option<Vec<Range<usize>>> {
        if call.previous_arguments.iter().any(Range::is_empty) {
            return None;
        }
        let caret = self.caret_byte()?;
        let rest = ValueEdit::at(self.text, caret)?.after;
        if !rest.starts_with(',') {
            return None;
        }
        let comma = self.text.len() - rest.len();
        let args = self.argument_list_at(comma)?;
        let close = args.child(args.child_count().checked_sub(1)?)?;
        if close.kind() != ")" || close.is_missing() {
            return None;
        }
        let mut ranges = call.previous_arguments.clone();
        ranges.push(caret..caret);
        let mut cursor = args.walk();
        for arg in argument_expressions(args, &mut cursor).filter(|arg| arg.start_byte() > comma) {
            if arg.has_error() || arg.byte_range().is_empty() {
                return None;
            }
            ranges.push(arg.byte_range());
        }
        if ranges.len() == call.previous_arguments.len() + 1 {
            return None;
        }
        if args.has_error() {
            let full = al_syntax::context::call_site_with_tree(
                &self.text[..close.start_byte()],
                Some(self.tree),
            )?;
            if full.before_name.len() != call.before_name.len()
                || full.previous_arguments.len() + 1 != ranges.len()
                || full.current_argument.is_empty()
            {
                return None;
            }
        }
        Some(ranges)
    }

    /// Use the same overload as inlay hints once the expression under
    /// edit is entirely to the left of the caret. A complete argument
    /// can end at a comma as well as at the closing parenthesis.
    pub(super) fn arguments_at_caret(
        &self,
        call: &CallSite<'_>,
        caret: usize,
    ) -> Option<Vec<Range<usize>>> {
        if call.current_argument.is_empty() {
            return None;
        }
        let args = self.argument_list_at(caret)?;
        if args.has_error() {
            return None;
        }
        let mut cursor = args.walk();
        let values: Vec<_> = argument_expressions(args, &mut cursor)
            .map(|arg| arg.byte_range())
            .collect();
        if values.get(call.previous_arguments.len())?.end > caret {
            return None;
        }
        Some(values)
    }

    /// Inlay hints have the last argument too. An optional tail can compete
    /// with a fixed overload: AddRange(true) and AddRange(Flags) differ.
    pub fn completed_signature(
        &self,
        arguments: &[Range<usize>],
        signatures: &[SignatureInfo],
    ) -> Option<usize> {
        let count = arguments.len();
        let candidates = Self::candidates_at(signatures, count.checked_sub(1)?);
        if candidates.len() < 2 {
            return candidates.first().copied();
        }
        let values = self.infer_arguments(arguments);
        // The parser accepts partial names like Fl in AddRange(Fl). Until
        // the name resolves, the auto-paired ')' is no evidence for preferring
        // a one-argument overload. Keep the order of the open call instead.
        let known = values.last()?.is_some();
        self.score_arguments(&values, signatures, &candidates)
            .into_iter()
            .min_by_key(|&(i, exact)| {
                let signature = &signatures[i];
                (
                    known && !signature.accepts_arity(count),
                    std::cmp::Reverse(exact),
                    known && signature.parameters.len() != count,
                )
            })
            .map(|(i, _)| i)
    }

    fn rank_arguments(
        &self,
        ranges: &[Range<usize>],
        signatures: &[SignatureInfo],
        candidates: Vec<usize>,
    ) -> Vec<usize> {
        if ranges.is_empty() || candidates.len() < 2 {
            return candidates;
        }
        let matches = self.compatible_signatures(ranges, signatures, &candidates);
        if matches.is_empty() {
            // The caller may still be correcting an invalid argument.
            return candidates;
        }
        matches.into_iter().map(|(index, _)| index).collect()
    }

    /// Keep the score so a call used as a receiver can distinguish a
    /// unique return type from a tie between unrelated overloads.
    pub(super) fn compatible_signatures(
        &self,
        ranges: &[Range<usize>],
        signatures: &[SignatureInfo],
        candidates: &[usize],
    ) -> Vec<(usize, usize)> {
        if candidates.is_empty() {
            return Vec::new();
        }
        let arguments = self.infer_arguments(ranges);
        let mut matches = self.score_arguments(&arguments, signatures, candidates);
        matches.sort_by_key(|&(_, exact)| std::cmp::Reverse(exact));
        matches
    }

    /// Infer surviving operands once, even for a Record with hundreds
    /// of methods. For () check just the required count. A name without
    /// parentheses accepts every method: its arguments come next.
    pub(super) fn edit_score(
        &self,
        edit: Option<&ValueEdit<'_>>,
    ) -> impl Fn(resolution::completion::Callable<'_>) -> Option<usize> + use<'_, 'a> {
        use resolution::completion::Callable;
        let arguments = edit
            .and_then(|edit| edit.arguments.as_deref())
            .map(|ranges| self.infer_arguments(ranges));
        move |method| {
            let Some(arguments) = &arguments else {
                return Some(0);
            };
            if arguments.is_empty() {
                return match method {
                    Callable::Source(_, declaration) => declaration
                        .and_then(resolution::calls::parameter_counts)
                        .is_none_or(|counts| counts.contains(&0)),
                    Callable::Package(method) => method.parameters.is_empty(),
                    Callable::Builtin(method) => !method.requires_arguments(),
                }
                .then_some(0);
            }
            let signature = super::signature::for_candidate(method);
            signature.accepts_arity(arguments.len()).then_some(())?;
            self.score_signature(arguments, &signature)
        }
    }

    fn infer_arguments(&self, ranges: &[Range<usize>]) -> Vec<Option<Argument>> {
        ranges
            .iter()
            .map(|range| self.argument(range.clone()))
            .collect()
    }

    fn score_arguments(
        &self,
        arguments: &[Option<Argument>],
        signatures: &[SignatureInfo],
        candidates: &[usize],
    ) -> Vec<(usize, usize)> {
        candidates
            .iter()
            .filter_map(|&index| {
                self.score_signature(arguments, &signatures[index])
                    .map(|score| (index, score))
            })
            .collect()
    }

    fn score_signature(
        &self,
        arguments: &[Option<Argument>],
        signature: &SignatureInfo,
    ) -> Option<usize> {
        let mut exact = 0;
        let fits = arguments.iter().enumerate().all(|(position, argument)| {
            let Some(parameter) = signature.parameter_at(position) else {
                return false;
            };
            let Some(argument) = argument else {
                return true;
            };
            let mut expected = TypeShape::parse(&parameter.type_name);
            self.qualify_subject(&mut expected);
            exact += usize::from(expected.overload_key() == argument.ty.overload_key());
            argument.fits(self, parameter, &expected)
        });
        fits.then_some(exact)
    }

    /// AssignmentCompatibility belongs to the destination enum. alc permits
    /// values of other enums only for such a destination, never by reference.
    fn accepts_other_enum(&self, target: &TypeSubject) -> bool {
        const PROPERTY: &str = "AssignmentCompatibility";
        let entries = match target {
            TypeSubject::Id(id) => self
                .workspace
                .symbols
                .get_by_id(al_symbols::ObjectKind::Enum, *id),
            TypeSubject::Name(_) => {
                let Some(name) = target.object_name() else {
                    return false;
                };
                let receiver = resolution::ResolvedType {
                    type_name: "Enum".into(),
                    type_subtype: Some(name.into()),
                };
                let mut local = None;
                resolution::workspace_objects::visit_receiver_sources(
                    self.workspace,
                    &receiver,
                    Some((self.uri, self.position)),
                    |source| {
                        let range = source.range;
                        if let Some(object) = source
                            .tree
                            .root_node()
                            .named_descendant_for_byte_range(range.start_byte, range.end_byte)
                        {
                            if let Some(value) = al_syntax::binding::object_property(
                                object,
                                source.text.as_bytes(),
                                PROPERTY,
                            ) {
                                local = Some(value.eq_ignore_ascii_case("true"));
                            }
                        }
                    },
                );
                if let Some(enabled) = local {
                    return enabled;
                }
                self.workspace.symbols.get_by_name(name)
            }
        };
        entries.iter().any(|entry| {
            entry.kind == al_symbols::ObjectKind::Enum
                && !al_symbols::source_availability::is_workspace_package(&entry.package)
                && entry.properties.iter().any(|property| {
                    property.name.eq_ignore_ascii_case(PROPERTY)
                        && property.value.eq_ignore_ascii_case("true")
                })
        })
    }

    fn argument_expression(&self, range: &Range<usize>) -> Option<Node<'_>> {
        if range.is_empty() {
            return None;
        }
        let node = self
            .tree
            .root_node()
            .named_descendant_for_byte_range(range.start, range.end)?;
        std::iter::successors(Some(node), |n| n.parent())
            .take_while(|n| n.byte_range() == *range)
            .find(|n| n.kind() == "expression")
    }

    /// Before indexing, check every operand, including those inside
    /// parentheses. Leave the actual type and overload rules to argument().
    pub(super) fn argument_is_local(&self, range: &Range<usize>) -> bool {
        let Some(expr) = self.argument_expression(range) else {
            return false;
        };
        !expr.has_error()
            && al_syntax::walk_tree_until(expr, &mut |node| {
                node.kind() != "postfix_expression" || self.operand_is_local(node)
            })
    }

    fn operand_is_local(&self, postfix: Node<'_>) -> bool {
        let Some(value) = postfix.named_child(0).and_then(|p| p.named_child(0)) else {
            return false;
        };
        if postfix.named_child_count() == 1 {
            if !matches!(value.kind(), "name" | "type_keyword") {
                return true;
            }
            let Some(raw) = self.text.get(value.byte_range()) else {
                return false;
            };
            if raw.eq_ignore_ascii_case("true") || raw.eq_ignore_ascii_case("false") {
                return true;
            }
            if let Some(var) = self
                .resolver
                .resolve_type(&raw.unquote_identifier(), self.position.into())
            {
                return !var.type_name.eq_ignore_ascii_case("Enum");
            }
        }
        // Do not consult package or object names while indexing. Even a
        // known function's return type can need a package for conversions.
        self.parameterless_value(postfix)
            .is_some_and(|ty| ty.type_subtype.is_none())
    }

    fn argument(&self, range: Range<usize>) -> Option<Argument> {
        let expression = self.argument_expression(&range)?;
        // infer_expression models scalar operators. Preserve a whole array
        // returned by the resolver without resolving its receiver twice.
        let array = Cell::new(None);
        let writable = Cell::new(false);
        let mut ty = TypeShape::infer_expression(expression, self.text.as_bytes(), |postfix| {
            let value = self.postfix_value(postfix)?;
            // A variable inside a larger expression, even (Flag), cannot
            // be passed by reference. Only a whole postfix can be storage.
            if postfix.byte_range() == range {
                writable.set(value.writable);
                if !value.ty.dimensions.is_empty() {
                    array.set(Some(value.ty));
                    return None;
                }
            }
            Some(value.ty)
        })
        .or_else(|| array.take())?;
        self.qualify_subject(&mut ty);
        Some(Argument {
            ty,
            writable: writable.get(),
        })
    }

    /// alc AL0193 relates the two CopyArray arguments, although their
    /// metadata names both elements Joker. Either array can be edited.
    pub(super) fn other_array_type(&self, call: &CallSite<'_>) -> Option<String> {
        let other = match call.active_parameter {
            0 => self.other_arguments(call)?.get(1)?.clone(),
            1 => call.previous_arguments.first()?.clone(),
            _ => return None,
        };
        let value = self.argument(other)?.ty;
        (!value.dimensions.is_empty()).then(|| value.to_text())
    }

    pub(super) fn postfix_type(&self, postfix: Node<'_>) -> Option<TypeShape> {
        self.postfix_value(postfix).map(|value| value.ty)
    }

    fn postfix_value(&self, postfix: Node<'_>) -> Option<Argument> {
        // Preserve the distinction between an explicitly qualified type
        // and a single name that happens to contain a dot.
        let value = postfix.named_child(0)?.named_child(0)?;
        let alone = postfix.named_child_count() == 1;
        if alone && matches!(value.kind(), "name" | "type_keyword") {
            let raw = value.utf8_text(self.text.as_bytes()).ok()?;
            if let Some(var) = self
                .resolver
                .resolve_type(&raw.unquote_identifier(), self.position.into())
            {
                return Some(Argument {
                    ty: TypeShape::parse(&resolution::type_text::variable_type_detail(&var)),
                    writable: var.scope != al_syntax::VariableScope::SelfImplicit,
                });
            }
        }
        let (ty, writable) = if let Some(ty) = self.parameterless_value(postfix) {
            (ty, false)
        } else if alone && matches!(value.kind(), "name" | "type_keyword") {
            // A static receiver such as ErrorInfo is not itself a value.
            if value.kind() == "type_keyword" {
                return None;
            }
            let ty = self
                .resolve_text(self.text.get(value.byte_range())?)
                .ok()??;
            (ty, false)
        } else {
            let super::receivers::ChainValue::Bound { ty, writable } = self
                .chain_value(resolution::access_path::Receiver {
                    postfix,
                    end: postfix.end_byte(),
                })
                .ok()??
            else {
                return None;
            };
            (ty, writable)
        };
        let detail =
            resolution::type_text::format_type_detail(&ty.type_name, ty.type_subtype.as_deref());
        Some(Argument {
            ty: TypeShape::parse(&detail),
            writable,
        })
    }
}

struct Argument {
    ty: TypeShape,
    writable: bool,
}

/// The scalar conversions in TypeShape deliberately leave arrays open.
/// AL checks rank and element type, ignoring extents and text lengths.
/// Compiler intrinsics can also specify an open rank (`array[]`).
pub(super) fn accepts_array(expected: &TypeShape, value: &TypeShape) -> bool {
    if value.dimensions.is_empty()
        || (!expected.dimensions.is_empty() && expected.dimensions.len() != value.dimensions.len())
    {
        return false;
    }
    if expected.keyword().eq_ignore_ascii_case("Joker") {
        return true;
    }
    if !expected.keyword().eq_ignore_ascii_case(value.keyword()) {
        return false;
    }
    match (&expected.subject, &value.subject) {
        (Some(target), Some(source)) => target.same_object(source) == Some(true),
        (None, None) => expected.arguments == value.arguments,
        _ => false,
    }
}

impl Argument {
    fn fits(
        &self,
        site: &CallContext<'_>,
        parameter: &SignatureParameterInfo,
        expected: &TypeShape,
    ) -> bool {
        let conversion = if parameter.is_var {
            if !self.writable {
                return false;
            }
            ConversionContext::VarArgument
        } else {
            ConversionContext::Argument
        };
        if resolution::type_text::split_array_element(&parameter.type_name).is_some() {
            return accepts_array(expected, &self.ty);
        }
        // An earlier argument of unknown type must not rule out an overload.
        site.scalar_compatibility(expected, &self.ty, conversion) != Some(false)
    }
}

impl CallContext<'_> {
    pub(super) fn scalar_compatibility(
        &self,
        expected: &TypeShape,
        actual: &TypeShape,
        conversion: ConversionContext,
    ) -> Option<bool> {
        if !actual.dimensions.is_empty() {
            // The offline documentation uses Any for untyped arguments.
            return Some(
                expected.keyword().eq_ignore_ascii_case("Joker")
                    || expected.keyword().eq_ignore_ascii_case("Any"),
            );
        }
        if expected.keyword().eq_ignore_ascii_case("Enum")
            && actual.keyword().eq_ignore_ascii_case("Enum")
        {
            if let (Some(target), Some(source)) = (&expected.subject, &actual.subject) {
                if target.same_object(source) == Some(false) {
                    return Some(
                        conversion != ConversionContext::VarArgument
                            && self.accepts_other_enum(target),
                    );
                }
            }
        }
        expected.accepts_value(actual, conversion)
    }
}
