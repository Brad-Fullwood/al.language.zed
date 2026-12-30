//! Resolve the parsed prefix of a member access in the same snapshot as
//! argument help. Tree-sitter already knows which dots and parentheses are
//! inside quotes, comments, argument lists or nested expressions.
use super::call_context::{argument_expressions, CallContext};
use super::signature;
use crate::resolution::{
    access_path::{self, Receiver},
    calls::ProcedureLookup,
    globals, members,
    type_text::{parse_type_expr, split_array_element},
    ResolvedType,
};
use al_emit::type_text::TypeShape;
use al_syntax::IdentifierText;
use al_workspace::WorkspaceStateError;
use tree_sitter::Node;

type Resolved = Result<Option<ResolvedType>, WorkspaceStateError>;

impl CallContext<'_> {
    pub(super) fn completion_receiver(&self) -> Resolved {
        if let Some(receiver) =
            access_path::completion_receiver(self.tree, self.text, self.position, &self.resolver)
        {
            return self.resolve_chain(receiver);
        }
        // The flat legacy grammar and some incomplete edits have no postfix.
        let Some((expr, _)) = access_path::receiver_chain_before(self.text, self.position) else {
            return Ok(None);
        };
        self.resolve_text(&expr)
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

    pub(crate) fn resolve_chain(&self, receiver: Receiver<'_>) -> Resolved {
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
            return self.resolve_text(receiver.text(self.text).unwrap_or_default());
        }
        let call = parts.next_if(|n| n.kind() == "call_suffix");
        let Some(mut ty) = self.primary_type(value, call)? else {
            return Ok(None);
        };
        for suffix in parts {
            if suffix.kind() == "index_suffix" {
                let Some((_, element)) = split_array_element(&ty.type_name) else {
                    return Ok(None);
                };
                ty = parse_type_expr(element);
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
            if suffix.kind() == "member_call_suffix" {
                let Some(help) = signature::receiver_signatures(self, &ty, &name, 0) else {
                    return Ok(None);
                };
                let Some(next) = self.call_result(Some(suffix), &help.signatures) else {
                    return Ok(None);
                };
                ty = next;
                continue;
            }
            let Some(resolved) = members::resolve_member_at(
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
            let next = if matches!(
                resolved.kind,
                crate::resolution::ResolvedMemberKind::Procedure { .. }
            ) {
                signature::receiver_signatures(self, &ty, &name, 0)
                    .and_then(|help| self.call_result(None, &help.signatures))
            } else {
                resolved.type_info
            };
            let Some(next) = next else { return Ok(None) };
            ty = next;
        }
        Ok(Some(ty))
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
        let signatures = signature::local_signatures(self, &name, 0);
        if signatures.is_empty() {
            let types = signature::builtin_types(self.workspace)?;
            return Ok(globals::return_type(&types, self.target(), &name).map(parse_type_expr));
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
