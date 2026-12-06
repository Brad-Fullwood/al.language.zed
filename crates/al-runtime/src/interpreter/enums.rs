//! Workspace enums: member lookup, the default value of an `Enum` variable,
//! and the enum methods (`AsInteger`, `Names`, `Ordinals`, `FromInteger`).

use al_syntax::IdentifierText;

use crate::interpreter::dispatch::DispatchCtx;
use crate::interpreter::eval_error;
use crate::interpreter::scope::Eval;
use crate::interpreter::value::Value;

/// The members of workspace enum `type_name`, in declaration order, as
/// `(name, ordinal)`. `None` without a workspace declaration. Only the enum
/// object itself is read, so another object in the same file never lends it
/// members.
pub(crate) fn workspace_enum_members(
    ctx: &DispatchCtx,
    type_name: &str,
) -> Option<Vec<(String, i64)>> {
    Some(
        workspace_enum_values(ctx, type_name)?
            .into_iter()
            .map(|(name, ordinal, _)| (name, ordinal))
            .collect(),
    )
}

/// The values of workspace enum `type_name`, in declaration order, as
/// `(name, ordinal, caption)`. The caption is the value's `Caption` property
/// as the source writes it, `None` when the value declares none.
pub(crate) fn workspace_enum_values(
    ctx: &DispatchCtx,
    type_name: &str,
) -> Option<Vec<(String, i64, Option<String>)>> {
    let path = ctx.source.find_object_of_kind(type_name, &["enum"])?;
    let (text, tree) = ctx.source.get_cached_parse(&path)?;
    let bytes = text.as_bytes();
    let mut cursor = tree.root_node().walk();
    let object = tree
        .root_node()
        .named_children(&mut cursor)
        .find(|object| {
            object.kind() == "object_declaration"
                && object
                    .child_by_field_name("kind")
                    .is_some_and(|kind| kind.kind() == "kw_enum")
                && object
                    .child_by_field_name("name")
                    .and_then(|name| name.utf8_text(bytes).ok())
                    .is_some_and(|name| name.unquote_identifier().eq_ignore_ascii_case(type_name))
        })?;
    let mut members = Vec::new();
    let mut stack = vec![object];
    while let Some(node) = stack.pop() {
        if node.kind() == "enum_value_declaration" {
            let name = node
                .child_by_field_name("name")
                .and_then(|name| name.utf8_text(bytes).ok())
                .map(|name| name.unquote_identifier().into_owned());
            let ordinal = node
                .child_by_field_name("id")
                .and_then(|id| id.utf8_text(bytes).ok())
                .and_then(|id| id.trim().parse::<i64>().ok());
            if let (Some(name), Some(ordinal)) = (name, ordinal) {
                let caption = property_text(node, bytes, "Caption")
                    .as_deref()
                    .and_then(first_string_literal);
                members.push((node.start_byte(), name, ordinal, caption));
            }
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    members.sort_by_key(|(start, _, _, _)| *start);
    Some(
        members
            .into_iter()
            .map(|(_, name, ordinal, caption)| (name, ordinal, caption))
            .collect(),
    )
}

/// The value text of property `name` on `node` or a node below it that is
/// not another enum value.
fn property_text(node: tree_sitter::Node<'_>, source: &[u8], name: &str) -> Option<String> {
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        if current.kind() == "property_assignment" {
            let matches = current
                .child_by_field_name("name")
                .and_then(|n| n.utf8_text(source).ok())
                .is_some_and(|n| n.trim().eq_ignore_ascii_case(name));
            if matches {
                let mut cursor = current.walk();
                let values: Vec<_> = current
                    .children_by_field_name("value", &mut cursor)
                    .collect();
                let start = values.first()?.start_byte();
                let end = values.last()?.end_byte();
                return std::str::from_utf8(source.get(start..end)?)
                    .ok()
                    .map(str::to_string);
            }
            continue;
        }
        let mut cursor = current.walk();
        stack.extend(
            current
                .named_children(&mut cursor)
                .filter(|child| current == node || child.kind() != "enum_value_declaration"),
        );
    }
    None
}

/// The first single quoted AL string in `text`, with `''` read as one quote:
/// `'Open Cap', Comment = 'x'` gives `Open Cap`.
pub(crate) fn first_string_literal(text: &str) -> Option<String> {
    let rest = text.trim_start().strip_prefix('\'')?;
    let mut out = String::new();
    let mut chars = rest.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\'' {
            if chars.peek() == Some(&'\'') {
                chars.next();
                out.push('\'');
            } else {
                return Some(out);
            }
        } else {
            out.push(ch);
        }
    }
    None
}

/// The prefix of the type name an `Option` value carries when its members
/// are known: `option:` then the `OptionMembers` text, and for a table field
/// with an `OptionCaption`, a U+0001 and the caption text.
pub(crate) const OPTION_TYPE_PREFIX: &str = "option:";

/// The type name of an Option value with these members and captions.
pub(crate) fn option_type_name(members: &str, captions: Option<&str>) -> String {
    match captions {
        Some(captions) => format!("{OPTION_TYPE_PREFIX}{members}\u{1}{captions}"),
        None => format!("{OPTION_TYPE_PREFIX}{members}"),
    }
}

/// An `OptionMembers` or `OptionCaption` list split at its commas, each item
/// trimmed and unquoted.
fn option_list(text: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for ch in text.chars() {
        match ch {
            '"' => quoted = !quoted,
            ',' if !quoted => items.push(std::mem::take(&mut current)),
            _ => current.push(ch),
        }
    }
    items.push(current);
    items
        .into_iter()
        .map(|item| item.trim().to_string())
        .collect()
}

/// The members and, where known, the captions of an Option type name made by
/// [`option_type_name`]. `None` for an enum or an Option of unknown origin.
pub(crate) fn option_lists(type_name: &str) -> Option<(Vec<String>, Option<Vec<String>>)> {
    let rest = type_name.strip_prefix(OPTION_TYPE_PREFIX)?;
    Some(match rest.split_once('\u{1}') {
        Some((members, captions)) => (option_list(members), Some(option_list(captions))),
        None => (option_list(rest), None),
    })
}

/// The ordinal and member name of `member` in the type of an Option or enum
/// value, matched without case. `None` when the type is not known or does
/// not have the member.
pub(crate) fn member_of_type(
    ctx: &DispatchCtx,
    type_name: &str,
    member: &str,
) -> Option<(String, i64)> {
    if let Some((members, _)) = option_lists(type_name) {
        return members
            .into_iter()
            .enumerate()
            .find(|(_, name)| name.eq_ignore_ascii_case(member))
            .map(|(ordinal, name)| (name, ordinal as i64));
    }
    if type_name.is_empty() {
        return None;
    }
    workspace_enum_members(ctx, type_name)?
        .into_iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(member))
}

/// The text Format 0 and 1, StrSubstNo and Message show for an Option or enum
/// value: the caption of its member, or its name where the declaration has no
/// caption (server rows format.enum, enum.cap.*, enum.nocap.*, opt.field.*,
/// format.opt.default). `Err` with the construct the local runtime cannot show
/// when the declaration is not in the workspace.
pub(crate) fn display_text(ctx: &DispatchCtx, value: &Value) -> Result<String, String> {
    let Value::Option {
        type_name, ordinal, ..
    } = value
    else {
        return Err("a value that is not an Option".to_string());
    };
    let index = usize::try_from(*ordinal).ok();
    if let Some((members, captions)) = option_lists(type_name) {
        let list = captions.unwrap_or(members);
        return Ok(index
            .and_then(|index| list.get(index).cloned())
            .unwrap_or_else(|| ordinal.to_string()));
    }
    if type_name.is_empty() {
        return Err("the caption of an Option value whose declaration is not known".to_string());
    }
    let values = workspace_enum_values(ctx, type_name).ok_or_else(|| {
        format!("the caption of a value of enum '{type_name}', which no workspace object declares")
    })?;
    // Server row enum.nozero.fresh: an ordinal no value declares shows as
    // the number.
    Ok(values
        .into_iter()
        .find(|(_, candidate, _)| candidate == ordinal)
        .map(|(name, _, caption)| caption.unwrap_or(name))
        .unwrap_or_else(|| ordinal.to_string()))
}

/// The ordinal of `type_name::member`.
pub(crate) fn workspace_enum_ordinal(
    ctx: &DispatchCtx,
    type_name: &str,
    member: &str,
) -> Option<i64> {
    workspace_enum_members(ctx, type_name)?
        .into_iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(member))
        .map(|(_, ordinal)| ordinal)
}

/// The zero value of `Enum "Type"`: ordinal 0, its member name filled in
/// when the value is shown (see [`with_member_names`]). For `Option A,B` the
/// first member, ordinal 0 (server row opt.local.fresh).
pub(crate) fn default_enum_value(type_text: &str) -> Option<Value> {
    let trimmed = type_text.trim();
    if let Some(members) = trimmed
        .get(..6)
        .filter(|head| head.eq_ignore_ascii_case("option"))
        .map(|_| trimmed[6..].trim())
        .filter(|members| !members.is_empty())
    {
        let type_name = option_type_name(members, None);
        let member = option_lists(&type_name)
            .and_then(|(members, _)| members.into_iter().next())
            .unwrap_or_default();
        return Some(Value::Option {
            type_name,
            member,
            ordinal: 0,
        });
    }
    let rest = trimmed
        .get(..4)
        .filter(|head| head.eq_ignore_ascii_case("enum"))?;
    let after = &trimmed[rest.len()..];
    if !after.starts_with(char::is_whitespace) {
        return None;
    }
    let type_name = after.trim().unquote_identifier().into_owned();
    (!type_name.is_empty()).then_some(Value::Option {
        type_name,
        member: String::new(),
        ordinal: 0,
    })
}

/// `values` with every enum value that has no member name yet (an enum
/// variable never assigned) named after its ordinal's member, as BC shows it.
pub(crate) fn with_member_names(mut values: Vec<Value>, ctx: &DispatchCtx) -> Vec<Value> {
    for value in &mut values {
        if let Value::Option {
            type_name,
            member,
            ordinal,
        } = value
        {
            if member.is_empty() {
                *member = member_name_of_ordinal(ctx, type_name, *ordinal);
            }
        }
    }
    values
}

/// The member name of `ordinal` in an Option or enum type, the ordinal as
/// text when the type does not name it.
fn member_name_of_ordinal(ctx: &DispatchCtx, type_name: &str, ordinal: i64) -> String {
    if let Some((members, _)) = option_lists(type_name) {
        return usize::try_from(ordinal)
            .ok()
            .and_then(|index| members.get(index).cloned())
            .unwrap_or_else(|| ordinal.to_string());
    }
    workspace_enum_members(ctx, type_name)
        .and_then(|members| {
            members
                .into_iter()
                .find(|(_, candidate)| *candidate == ordinal)
                .map(|(name, _)| name)
        })
        .unwrap_or_else(|| ordinal.to_string())
}

/// `args` of a call that shows values as text (Format, StrSubstNo, Message,
/// Error, Confirm) with every Option or enum value replaced by the text the
/// server shows for it, its caption. Format with format number 2 or 9 shows
/// the ordinal, so its value stays. `Err` names the construct the local
/// runtime cannot show.
pub(crate) fn with_captions(
    procedure: &str,
    mut args: Vec<Value>,
    ctx: &DispatchCtx,
) -> Result<Vec<Value>, String> {
    let shown: &[usize] = match procedure.to_ascii_lowercase().as_str() {
        "format" if !matches!(args.get(2), Some(Value::Integer(2 | 9))) => &[0],
        "strsubstno" | "message" | "error" | "confirm" => &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
        _ => return Ok(args),
    };
    let option_format = procedure.eq_ignore_ascii_case("format")
        && matches!(args.first(), Some(Value::Option { .. }));
    for (index, value) in args.iter_mut().enumerate() {
        if matches!(value, Value::Option { .. }) && shown.contains(&index) {
            *value = Value::Text(display_text(ctx, value)?);
        }
    }
    // Server rows opt.field.1, enum.cap.1: format 1 of an Option shows the
    // caption, as format 0 does.
    if option_format && matches!(args.get(2), Some(Value::Integer(1))) {
        args[2] = Value::Integer(0);
    }
    Ok(args)
}

/// `Evaluate(var X, text)` on an Option or enum `X`: the member whose name
/// or caption is `text` in any case, or whose ordinal `text` spells (server
/// rows evaluate.opt.*, evaluate.enum.*, evaluate.option.*). `Ok(None)` when
/// nothing matches. `Err` names the construct the local runtime cannot read.
pub(crate) fn evaluate_option(
    ctx: &DispatchCtx,
    target: &Value,
    text: &str,
) -> Result<Option<Value>, String> {
    let Value::Option { type_name, .. } = target else {
        return Err("Evaluate into a value that is not an Option".to_string());
    };
    let entries = type_entries(ctx, type_name)?;
    let wanted = text.trim();
    let found = entries
        .iter()
        .find(|(name, _, caption)| {
            name.eq_ignore_ascii_case(wanted) || caption.eq_ignore_ascii_case(wanted)
        })
        .or_else(|| {
            let number = wanted.parse::<i64>().ok()?;
            entries.iter().find(|(_, ordinal, _)| *ordinal == number)
        });
    Ok(found.map(|(name, ordinal, _)| Value::Option {
        type_name: type_name.clone(),
        member: name.clone(),
        ordinal: *ordinal,
    }))
}

/// The text of a failed `Evaluate` into an Option or enum as a statement:
/// `'Gamma' is not an option. The existing options are: Alpha,Beta Two`,
/// the list in captions (server rows evaluate.option.bad, evaluate.enum.bad).
pub(crate) fn evaluate_option_failure(
    ctx: &DispatchCtx,
    target: &Value,
    text: &str,
) -> Result<String, String> {
    let Value::Option { type_name, .. } = target else {
        return Err("Evaluate into a value that is not an Option".to_string());
    };
    let captions: Vec<String> = type_entries(ctx, type_name)?
        .into_iter()
        .map(|(_, _, caption)| caption)
        .collect();
    Ok(format!(
        "'{text}' is not an option. The existing options are: {}",
        captions.join(",")
    ))
}

/// Every member of an Option or enum type as `(name, ordinal, caption)`, the
/// caption being the name where the declaration has none.
fn type_entries(ctx: &DispatchCtx, type_name: &str) -> Result<Vec<(String, i64, String)>, String> {
    if let Some((members, captions)) = option_lists(type_name) {
        return Ok(members
            .into_iter()
            .enumerate()
            .map(|(index, name)| {
                let caption = captions
                    .as_ref()
                    .and_then(|captions| captions.get(index).cloned())
                    .unwrap_or_else(|| name.clone());
                (name, index as i64, caption)
            })
            .collect());
    }
    if type_name.is_empty() {
        return Err("the members of an Option value whose declaration is not known".to_string());
    }
    workspace_enum_values(ctx, type_name)
        .map(|values| {
            values
                .into_iter()
                .map(|(name, ordinal, caption)| {
                    let caption = caption.unwrap_or_else(|| name.clone());
                    (name, ordinal, caption)
                })
                .collect()
        })
        .ok_or_else(|| {
            format!("the members of enum '{type_name}', which no workspace object declares")
        })
}

/// The methods on an enum value the dispatch runs, lower case.
pub const ENUM_METHODS: &[&str] = &["asinteger", "names", "ordinals"];

/// Enum instance methods the local runtime implements.
pub fn supports_enum_method(method: &str) -> bool {
    ENUM_METHODS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(method))
}

/// `value.Method()` on an enum value.
pub(crate) fn dispatch_enum_method(
    value: &Value,
    method: &str,
    args: &[Value],
    ctx: &DispatchCtx,
) -> Eval {
    let Value::Option {
        type_name, ordinal, ..
    } = value
    else {
        return eval_error(format!("{method} needs an enum value"));
    };
    if !args.is_empty() {
        return eval_error(format!("{method} takes no arguments"));
    }
    match method.to_ascii_lowercase().as_str() {
        "asinteger" => Eval::Normal(Value::Integer(*ordinal)),
        "names" | "ordinals" => dispatch_enum_static(type_name, method, args, ctx),
        other => crate::interpreter::unsupported_error(format!("the enum method {other}")),
    }
}

/// `Enum::"Type".Method(...)`: FromInteger, Names and Ordinals.
pub(crate) fn dispatch_enum_static(
    type_name: &str,
    method: &str,
    args: &[Value],
    ctx: &DispatchCtx,
) -> Eval {
    let Some(members) = workspace_enum_members(ctx, type_name) else {
        return crate::interpreter::unsupported_error(format!(
            "the enum '{type_name}', which no workspace object declares"
        ));
    };
    match (method.to_ascii_lowercase().as_str(), args) {
        ("names", []) => Eval::Normal(Value::text_list(
            members
                .into_iter()
                .map(|(name, _)| Value::Text(name))
                .collect(),
        )),
        ("ordinals", []) => Eval::Normal(Value::typed_list(
            "Integer",
            members
                .into_iter()
                .map(|(_, ordinal)| Value::Integer(ordinal))
                .collect(),
        )),
        ("frominteger", [Value::Integer(wanted)]) => {
            match members.into_iter().find(|(_, ordinal)| ordinal == wanted) {
                Some((member, ordinal)) => Eval::Normal(Value::Option {
                    type_name: type_name.to_string(),
                    member,
                    ordinal,
                }),
                None => eval_error(format!("{wanted} is not an ordinal of enum '{type_name}'")),
            }
        }
        (other, _) => {
            crate::interpreter::unsupported_error(format!("the call {other} on enum '{type_name}'"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interpreter::dispatch::routing::dispatch_call;
    use crate::interpreter::dispatch::test_support::{ctx, error_of, ok};
    use crate::interpreter::value::ERROR_TYPE_UNSUPPORTED;

    fn option(type_name: &str, member: &str, ordinal: i64) -> Value {
        Value::Option {
            type_name: type_name.to_string(),
            member: member.to_string(),
            ordinal,
        }
    }

    #[test]
    fn an_option_field_shows_its_caption_and_ordinal() {
        let mut ctx = ctx();
        let status = option(
            &option_type_name("Open,\"In Progress\"", Some("Open Cap,In Progress Cap")),
            "In Progress",
            1,
        );
        let shown = dispatch_call(None, "Format", vec![status.clone()], &mut ctx);
        assert_eq!(ok(shown), Value::Text("In Progress Cap".into()));
        let ordinal = dispatch_call(
            None,
            "Format",
            vec![status, Value::Integer(0), Value::Integer(9)],
            &mut ctx,
        );
        assert_eq!(ok(ordinal), Value::Text("1".into()));
    }

    #[test]
    fn a_package_enum_with_no_source_is_not_run_locally() {
        let mut ctx = ctx();
        let value = option("Package Enum", "Second", 1);
        let error = error_of(dispatch_call(None, "Format", vec![value.clone()], &mut ctx));
        assert_eq!(error.error_type.as_deref(), Some(ERROR_TYPE_UNSUPPORTED));
        // Format 1 also renders the caption, so it needs the enum declaration.
        let error_fmt1 = error_of(dispatch_call(
            None,
            "Format",
            vec![value.clone(), Value::Integer(0), Value::Integer(1)],
            &mut ctx,
        ));
        assert_eq!(
            error_fmt1.error_type.as_deref(),
            Some(ERROR_TYPE_UNSUPPORTED)
        );
        // StrSubstNo formats captions too, so a package enum raises the gap.
        let error_subst = error_of(dispatch_call(
            None,
            "StrSubstNo",
            vec![Value::Text("%1".into()), value.clone()],
            &mut ctx,
        ));
        assert_eq!(
            error_subst.error_type.as_deref(),
            Some(ERROR_TYPE_UNSUPPORTED)
        );
        // Evaluate needs the enum members/captions, so a package enum reports the gap.
        let eval_err = evaluate_option(&ctx, &value, "Second")
            .expect_err("package enum Evaluate must report a gap");
        assert!(eval_err.contains("Package Enum"), "{eval_err}");
        let eval_fail_err = evaluate_option_failure(&ctx, &value, "Bogus")
            .expect_err("package enum Evaluate failure must report a gap");
        assert!(eval_fail_err.contains("Package Enum"), "{eval_fail_err}");
        // Static methods that inspect members raise the gap; AsInteger and ordinal formats (2, 9) do not.
        for method in ["Names", "Ordinals"] {
            let static_err = error_of(dispatch_enum_static("Package Enum", method, &[], &ctx));
            assert_eq!(
                static_err.error_type.as_deref(),
                Some(ERROR_TYPE_UNSUPPORTED),
                "{method}"
            );
        }
        let from_int_err = error_of(dispatch_enum_static(
            "Package Enum",
            "FromInteger",
            &[Value::Integer(1)],
            &ctx,
        ));
        assert_eq!(
            from_int_err.error_type.as_deref(),
            Some(ERROR_TYPE_UNSUPPORTED)
        );
        assert_eq!(
            ok(dispatch_enum_method(&value, "AsInteger", &[], &ctx)),
            Value::Integer(1)
        );
        // The ordinal needs no declaration.
        for fmt in [2, 9] {
            let ordinal = dispatch_call(
                None,
                "Format",
                vec![value.clone(), Value::Integer(0), Value::Integer(fmt)],
                &mut ctx,
            );
            assert_eq!(ok(ordinal), Value::Text("1".into()));
        }
    }

    #[test]
    fn an_option_of_unknown_origin_is_not_run_locally() {
        let mut ctx = ctx();
        let error = error_of(dispatch_call(
            None,
            "StrSubstNo",
            vec![Value::Text("%1".into()), option("", "Beta", 1)],
            &mut ctx,
        ));
        assert_eq!(error.error_type.as_deref(), Some(ERROR_TYPE_UNSUPPORTED));
    }

    #[test]
    fn option_lists_read_quoted_members_and_captions() {
        let (members, captions) =
            option_lists(&option_type_name(" ,\"Beta, Two\"", Some("Blank,Beta Two"))).unwrap();
        assert_eq!(members, vec!["", "Beta, Two"]);
        assert_eq!(captions.unwrap(), vec!["Blank", "Beta Two"]);
        assert_eq!(
            first_string_literal("'It''s', Comment = 'x'").as_deref(),
            Some("It's")
        );
    }
}
