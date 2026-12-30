//! Resolve the parsed prefix of a member access in the same snapshot as
//! argument help. Tree-sitter already knows which dots and parentheses are
//! inside quotes, comments, argument lists or nested expressions.
use super::call_context::{argument_expressions, CallContext};
use super::signature;
use crate::resolution::{
    access_path::{self, Receiver},
    calls::ProcedureLookup,
    completion::MemberList,
    members,
    type_text::{parse_type_expr, split_array_element},
    ResolvedMemberKind, ResolvedType,
};
use al_emit::type_text::TypeShape;
use al_syntax::IdentifierText;
use al_workspace::WorkspaceStateError;
use tree_sitter::Node;

type Resolved = Result<Option<ResolvedType>, WorkspaceStateError>;

/// A failed lookup can still be completed by the compiler. A declaration
/// known to be inaccessible must not fall back to the general value menu.
pub(super) enum ChainValue {
    Inaccessible,
    Bound { ty: ResolvedType, writable: bool },
}

impl CallContext<'_> {
    pub(super) fn completion_receiver(
        &self,
    ) -> Result<Option<(ResolvedType, MemberList)>, WorkspaceStateError> {
        if let Some(receiver) =
            access_path::completion_receiver(self.tree, self.text, self.position, &self.resolver)
        {
            let list = MemberList::for_receiver(receiver.text(self.text).unwrap_or_default());
            return Ok(self.resolve_chain(receiver)?.map(|ty| (ty, list)));
        }
        // The flat legacy grammar and some incomplete edits have no postfix.
        let Some((expr, _)) = access_path::receiver_chain_before(self.text, self.position) else {
            return Ok(None);
        };
        Ok(self
            .resolve_text(&expr)?
            .map(|ty| (ty, MemberList::for_receiver(&expr))))
    }

    pub(super) fn resolve_text(&self, expr: &str) -> Resolved {
        members::resolve_receiver(
            self.workspace,
            self.uri,
            &self.resolver,
            expr,
            self.position,
        )
    }

    /// In 'with Cust do Status := |;' recovery may put the semicolon and
    /// cursor outside WITH. Anchor at the name that is already present.
    pub(super) fn value_field(
        &self,
        expr: &str,
        start: usize,
    ) -> Result<Option<members::AccessTarget>, WorkspaceStateError> {
        let Some(node) = self
            .tree
            .root_node()
            .descendant_for_byte_range(start, start + expr.len())
        else {
            return Ok(None);
        };
        members::scoped_field(
            self.workspace,
            (self.uri, self.position),
            self.text.as_bytes(),
            &self.resolver,
            node,
            &expr.unquote_identifier(),
            false,
        )
    }

    pub(crate) fn resolve_chain(&self, receiver: Receiver<'_>) -> Resolved {
        Ok(match self.chain_value(receiver)? {
            Some(ChainValue::Bound { ty, .. }) => Some(ty),
            _ => None,
        })
    }

    /// Return the type and whether the final access denotes storage. AL
    /// lets a field and a parameterless method have identical dot syntax.
    pub(super) fn chain_value(
        &self,
        receiver: Receiver<'_>,
    ) -> Result<Option<ChainValue>, WorkspaceStateError> {
        let Receiver { postfix, end } = receiver;
        let mut cursor = postfix.walk();
        let mut parts = postfix
            .named_children(&mut cursor)
            .take_while(|n| n.end_byte() <= end)
            .filter(|n| n.kind() != "comment")
            .peekable();
        let Some(value) = parts.next().and_then(|n| n.named_child(0)) else {
            return Ok(None);
        };
        // Scope resolution has its own rules for Enum::Type::Value and
        // options. Only split a real scope suffix, never a literal "::".
        if parts.peek().is_some_and(|n| n.kind() == "scope_suffix") {
            let ty = self.resolve_text(receiver.text(self.text).unwrap_or_default())?;
            return Ok(ty.map(|ty| ChainValue::Bound {
                ty,
                writable: false,
            }));
        }
        let call = parts.next_if(|n| n.kind() == "call_suffix");
        let Some(mut ty) = self.primary_type(value, call)? else {
            return Ok(None);
        };
        let mut writable = false;
        for (index, suffix) in parts.enumerate() {
            if suffix.kind() == "index_suffix" {
                let Some((_, element)) = split_array_element(&ty.type_name) else {
                    return Ok(None);
                };
                ty = parse_type_expr(element);
                writable = true;
                continue;
            }
            let Some(member) = suffix.child_by_field_name("member") else {
                return Ok(None);
            };
            let Some(name) = al_syntax::node_text_clean(member, self.text.as_bytes()) else {
                return Ok(None);
            };
            // AL permits F.Pick and F.Pick(). Neither spelling proves
            // which source owns Pick when the receiver is duplicated.
            if crate::resolution::workspace_objects::ambiguous_receiver_source(
                self.workspace,
                self.uri,
                &ty,
            ) {
                return Ok(None);
            }
            let on_this = index == 0
                && self
                    .text
                    .get(value.byte_range())
                    .is_some_and(|name| name.eq_ignore_ascii_case("this"));
            if suffix.kind() == "member_call_suffix" {
                let Some(help) = signature::receiver_signatures(self, &ty, &name, 0, !on_this)
                else {
                    return Ok(None);
                };
                let Some(next) = self.call_result(Some(suffix), &help.signatures) else {
                    return Ok(None);
                };
                ty = next;
                writable = false;
                continue;
            }
            let Some(member) = members::resolve_member_at(
                self.workspace,
                self.uri,
                &ty,
                &name,
                ProcedureLookup::Call(Some(0)),
                Some(self.position),
            )?
            else {
                return Ok(None);
            };
            // The shared resolver also serves navigation, where jumping to
            // an inaccessible declaration is useful. It isn't a valid value
            // for a following assignment, member or scope operator.
            if matches!(member.kind, ResolvedMemberKind::Variable { .. }) && !on_this {
                return Ok(Some(ChainValue::Inaccessible));
            }
            if on_this
                && matches!(member.kind, ResolvedMemberKind::Field { .. })
                && self
                    .resolver
                    .variables_at(self.position.into())
                    .iter()
                    .any(|var| {
                        var.scope == al_syntax::VariableScope::Global
                            && var.name.is_identifier(&name)
                    })
            {
                // AL0275: only Rec.Name disambiguates a field from a global.
                return Ok(Some(ChainValue::Inaccessible));
            }
            writable = matches!(
                member.kind,
                ResolvedMemberKind::Field { .. } | ResolvedMemberKind::Variable { .. }
            );
            let next = if matches!(member.kind, ResolvedMemberKind::Procedure { .. }) {
                signature::receiver_signatures(self, &ty, &name, 0, !on_this)
                    .and_then(|help| self.call_result(None, &help.signatures))
            } else {
                member.type_info
            };
            let Some(next) = next else { return Ok(None) };
            ty = next;
        }
        Ok(Some(ChainValue::Bound { ty, writable }))
    }

    fn primary_type(&self, value: Node<'_>, call: Option<Node<'_>>) -> Resolved {
        let source = self.text.as_bytes();
        let Some(raw) = self.text.get(value.byte_range()) else {
            return Ok(None);
        };
        match value.kind() {
            "string" => {
                return Ok(Some(parse_type_expr(if al_syntax::is_char_literal(raw) {
                    "Char"
                } else {
                    "Text"
                })))
            }
            "parenthesized_expression" => {
                let Some(expr) = value
                    .named_children(&mut value.walk())
                    .find(|n| n.kind() == "expression")
                else {
                    return Ok(None);
                };
                let ty = TypeShape::infer_expression(expr, source, |node| self.postfix_type(node));
                return Ok(ty.map(|ty| parse_type_expr(&ty.to_text())));
            }
            "name" => {}
            "type_keyword" if call.is_some() => {}
            _ => return self.resolve_text(raw),
        }
        let name = raw.unquote_identifier();
        if call.is_none() {
            // A variable wins over an implicit parameterless call. An
            // explicit pair of parentheses selects a procedure instead.
            if let Some(ty) = self.resolve_text(raw)? {
                return Ok(Some(ty));
            }
        }
        self.named_call_result(&name, call)
    }

    /// In a value position AL permits omitting the parentheses. Resolve
    /// these calls before looking up a same-named object. Static receivers
    /// in longer chains still use primary_type's receiver precedence.
    pub(super) fn parameterless_value(&self, postfix: Node<'_>) -> Option<ResolvedType> {
        let mut cursor = postfix.walk();
        let mut parts = postfix
            .named_children(&mut cursor)
            .filter(|n| n.kind() != "comment");
        let value = parts.next()?.named_child(0)?;
        if !matches!(value.kind(), "name" | "type_keyword") {
            return None;
        }
        let raw = self.text.get(value.byte_range())?;
        let suffix = parts.next();
        if parts.next().is_some() {
            return None;
        }
        if let Some(args) = suffix.and_then(|s| s.child_by_field_name("call")) {
            if args.has_error()
                || argument_expressions(args, &mut args.walk())
                    .next()
                    .is_some()
            {
                return None;
            }
        }
        match suffix {
            None => self
                .named_call_result(&raw.unquote_identifier(), None)
                .ok()?,
            Some(s) if s.kind() == "call_suffix" => self
                .named_call_result(&raw.unquote_identifier(), Some(s))
                .ok()?,
            Some(s)
                if raw.eq_ignore_ascii_case("this")
                    && matches!(s.kind(), "member_suffix" | "member_call_suffix") =>
            {
                // this.Today() must not fall back to the global Today().
                let name = al_syntax::node_text_clean(
                    s.child_by_field_name("member")?,
                    self.text.as_bytes(),
                )?;
                let signatures = signature::local_signatures(self, &name, 0);
                self.call_result(
                    suffix.filter(|s| s.kind() == "member_call_suffix"),
                    &signatures,
                )
            }
            _ => None,
        }
    }

    fn named_call_result(&self, name: &str, call: Option<Node<'_>>) -> Resolved {
        let mut signatures = signature::local_signatures(self, name, 0);
        if signatures.is_empty() {
            let types = signature::builtin_types(self.workspace)?;
            signatures = signature::global_signatures(self, &types, name, 0);
        }
        Ok(self.call_result(call, &signatures))
    }

    fn call_result(
        &self,
        call: Option<Node<'_>>,
        signatures: &[signature::SignatureInfo],
    ) -> Option<ResolvedType> {
        let mut ranges = Vec::new();
        if let Some(call) = call {
            let args = call
                .child_by_field_name("call")
                .filter(|n| !n.has_error())?;
            ranges.extend(argument_expressions(args, &mut args.walk()).map(|n| n.byte_range()));
        }
        let candidates: Vec<_> = signatures
            .iter()
            .enumerate()
            .filter_map(|(i, sig)| sig.accepts_arity(ranges.len()).then_some(i))
            .collect();
        let result = |i: usize| signatures[i].return_type.as_deref();
        match candidates.as_slice() {
            [] => return None,
            [only] => return result(*only).map(parse_type_expr),
            _ => {}
        }
        let matches = self.compatible_signatures(&ranges, signatures, &candidates);
        let &(best, score) = matches.first()?;
        let ty = result(best)?;
        // Unknown arguments may still leave several equally good overloads.
        // Never borrow the first one's menu if its siblings return other types.
        matches
            .iter()
            .skip(1)
            .take_while(|(_, s)| *s == score)
            .all(|&(i, _)| result(i).is_some_and(|r| ty.is_identifier(r)))
            .then(|| parse_type_expr(ty))
    }
}
