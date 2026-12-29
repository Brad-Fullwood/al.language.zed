//! Re-emit a restricted AL syntax tree, binding routine locals before lowering.
//! The editor formatter preserves comments and the navigation reference search
//! also reports member names. Neither can safely regenerate executable input.
use al_syntax::{binding, traversal::walk_with_ancestors, AlParser, IdentifierText};
use std::collections::{HashMap, HashSet};
use tree_sitter::{Node, Tree};

use super::bytecode::{self, Number};

const UNSUPPORTED: &str = "Unsupported AL construct in the compiled app.";
const AMBIGUOUS: &str = "Cannot resolve a local variable safely in this AL construct.";

fn parse(source: &str) -> Result<Tree, String> {
    let parsed = AlParser::parse_quick(source);
    if parsed.tree.root_node().has_error() || !parsed.errors.is_empty() {
        return Err("AL syntax check failed during compiled emission.".into());
    }
    Ok(parsed.tree)
}

#[derive(Default)]
struct Names {
    reserved: HashSet<String>,
    next: usize,
    next_decimal: usize,
}

impl Names {
    fn fresh(&mut self) -> String {
        Self::allocate(&mut self.reserved, &mut self.next, "zrt")
    }

    fn temporary(&mut self, number: Number) -> String {
        // Decimal routines previously used only the shared program counter.
        // Keep later Integer routines byte-stable while avoiding user names.
        match number {
            Number::Integer => self.fresh(),
            Number::Decimal => Self::allocate(&mut self.reserved, &mut self.next_decimal, "zrtd"),
        }
    }

    fn allocate(reserved: &mut HashSet<String>, next: &mut usize, prefix: &str) -> String {
        loop {
            *next += 1;
            let name = format!("{prefix}{next}");
            if reserved.insert(name.clone()) {
                return name;
            }
        }
    }
}

fn key(text: &str) -> String {
    text.unquote_identifier().identifier_key()
}

// Object headers, control arguments and dimensions have recovery productions
// that accept arbitrary token lists. Require the supported shapes explicitly.
fn parts(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|n| n.kind() != "comment")
        .collect()
}

// ObjectNames records whether a global is a record, not its exact type.
// Index each Card once, permanently excluding duplicate declarations.
fn card_codeunits(page: Node, source: &str) -> HashSet<String> {
    let mut globals = HashMap::new();
    super::helpers::declarations(page, source, |scope, decl, name| {
        if scope != page {
            return;
        }
        let mut parents = binding::ancestors(decl);
        let global = decl.kind() == "regular_variable_declaration"
            && parents
                .next()
                .is_some_and(|n| n.kind() == "object_variable_declaration" && parts(n).len() == 1)
            && parents
                .next()
                .is_some_and(|n| n.kind() == "object_var_section")
            && parents.next() == page.child_by_field_name("body");
        let codeunit = global
            && decl.child_by_field_name("type").is_some_and(|ty| {
                let children = parts(ty);
                let [kind, subtype] = children.as_slice() else {
                    return false;
                };
                kind.kind() == "kw_codeunit"
                    && subtype.kind() == "name_or_keyword"
                    && !key(&source[subtype.byte_range()]).is_empty()
            });
        globals
            .entry(name)
            .and_modify(|v| *v = false)
            .or_insert(codeunit);
    });
    globals
        .into_iter()
        .filter_map(|(name, valid)| valid.then_some(name))
        .collect()
}

// Only a Card without an implicit record can use these visible display calls.
fn card_page<'a>(field: Node<'a>, source: &str) -> Option<Node<'a>> {
    let keyword = |n: &Node| {
        n.child_by_field_name("keyword")
            .map(|k| key(&source[k.byte_range()]))
    };
    let mut parents = binding::ancestors(field)
        .filter(|n| n.kind() != "object_body")
        .skip_while(|n| keyword(n).as_deref() == Some("group"));
    let area = parents.next()?;
    let layout = parents.next()?;
    let page = parents.next()?;
    if keyword(&area)? != "area"
        || keyword(&layout)? != "layout"
        || page.child_by_field_name("kind")?.kind() != "kw_page"
    {
        return None;
    }
    let args = parts(area);
    let content = parts(*args.get(1)?);
    if !matches!(content.as_slice(), [n] if source[n.byte_range()].eq_ignore_ascii_case("Content"))
    {
        return None;
    }
    let mut card = false;
    for property in parts(page.child_by_field_name("body")?)
        .into_iter()
        .filter(|p| p.kind() == "property_assignment")
    {
        let prop = property.child_by_field_name("name")?;
        match key(&source[prop.byte_range()]).as_str() {
            "sourcetable" => return None,
            "pagetype" => {
                let value = property.child_by_field_name("value")?;
                if card
                    || parts(property).len() != 3
                    || !source[value.byte_range()].eq_ignore_ascii_case("Card")
                {
                    return None;
                }
                card = true;
            }
            _ => {}
        }
    }
    card.then_some(page)
}

fn numeric_arguments(args: Node, source: &str) -> bool {
    let values = parts(args);
    args.kind() == "parenthesized_block"
        && values.len() % 2 == 1
        && values.iter().enumerate().all(|(i, n)| {
            if i % 2 == 1 {
                n.kind() == "comma"
            } else {
                n.kind() == "decimal"
                    || (n.kind() == "integer"
                        && source[n.byte_range()].bytes().all(|b| b.is_ascii_digit()))
            }
        })
}

// Property values are flat atom lists. A computed field must not introduce
// another source expression, an executable property or a nested declaration.
fn display_property(property: Node, source: &str) -> bool {
    if property.kind() != "property_assignment" {
        return false;
    }
    let children = parts(property);
    let [name, value, qualifiers @ .., end] = children.as_slice() else {
        return false;
    };
    let boolean = |n: Node| {
        matches!(
            source[n.byte_range()].to_ascii_lowercase().as_str(),
            "true" | "false"
        )
    };
    let string = |n: Node| matches!(n.kind(), "string" | "verbatim_string");
    if end.kind() != "semicolon" {
        return false;
    }
    match key(&source[name.byte_range()]).as_str() {
        "caption" | "tooltip" => {
            string(*value)
                && qualifiers.chunks(4).all(|chunk| {
                    let [comma, qualifier, op, literal] = chunk else {
                        return false;
                    };
                    comma.kind() == "comma"
                        && &source[op.byte_range()] == "="
                        && match source[qualifier.byte_range()].to_ascii_lowercase().as_str() {
                            "comment" => string(*literal),
                            "locked" => boolean(*literal),
                            "maxlength" => literal.kind() == "integer",
                            _ => false,
                        }
                })
        }
        "applicationarea" | "importance" | "style" => {
            qualifiers.is_empty() && binding::is_name_node(*value)
        }
        "visible" | "editable" | "enabled" | "showcaption" | "blankzero" | "multiline" => {
            qualifiers.is_empty() && boolean(*value)
        }
        _ => false,
    }
}

fn page_section(node: Node, source: &str, cards: &mut HashMap<usize, HashSet<String>>) -> bool {
    let children = parts(node);
    let Some(kw) = node.child_by_field_name("keyword") else {
        return false;
    };
    let keyword = key(&source[kw.byte_range()]);
    match children.as_slice() {
        [_, body] => {
            body.kind() == "object_body" && matches!(keyword.as_str(), "layout" | "actions")
        }
        [_, args, body] if args.kind() == "parenthesized_block" && body.kind() == "object_body" => {
            match parts(*args).as_slice() {
                [name] => {
                    binding::is_name_node(*name)
                        && matches!(keyword.as_str(), "area" | "group" | "action")
                }
                [name, sep, value] => {
                    keyword == "field"
                        && binding::is_name_node(*name)
                        && sep.kind() == "semicolon"
                        && binding::is_name_node(*value)
                }
                [name, sep, receiver, dot, method, arguments] => {
                    let Some(receiver_name) =
                        super::helpers::reference_key(&source[receiver.byte_range()])
                    else {
                        return false;
                    };
                    keyword == "field"
                        && binding::is_name_node(*name)
                        && sep.kind() == "semicolon"
                        && receiver.kind() == "identifier"
                        && !matches!(receiver_name.as_str(), "rec" | "xrec" | "currpage")
                        && dot.kind() == "operator"
                        && &source[dot.byte_range()] == "."
                        && method.kind() == "identifier"
                        && super::helpers::reference_key(&source[method.byte_range()]).is_some()
                        && numeric_arguments(*arguments, source)
                        && parts(*body)
                            .into_iter()
                            .all(|p| display_property(p, source))
                        && card_page(node, source).is_some_and(|page| {
                            cards
                                .entry(page.id())
                                .or_insert_with(|| card_codeunits(page, source))
                                .contains(&receiver_name)
                        })
                }
                _ => false,
            }
        }
        _ => false,
    }
}

// Captions and tooltips use flat property values, unlike a Label declaration.
// Drop the complete ", Comment = '...'" group. Preserve the actual displayed
// string and every other qualifier, including Locked and MaxLength.
fn omit_translation_notes(node: Node, source: &str, omit: &mut HashSet<usize>) -> bool {
    let children = parts(node);
    for (i, child) in children.iter().enumerate() {
        if !source[child.byte_range()].eq_ignore_ascii_case("Comment") {
            continue;
        }
        if i == 0 {
            return false;
        }
        if children[i - 1].kind() != "comma" {
            continue;
        }
        let Some([comma, name, op, note]) = children.get(i - 1..i + 3) else {
            return false;
        };
        if &source[op.byte_range()] != "=" || !matches!(note.kind(), "string" | "verbatim_string") {
            return false;
        }
        omit.extend([comma, name, op, note].map(|part| part.start_byte()));
    }
    true
}

// Only individual tokens survive. In particular a documentation comment owns
// an entire XML subtree, so dropping just the delimiter would leak its text.
fn tokens(root: Node, source: &str, names: &mut Names, strict: bool) -> Result<String, String> {
    let mut out = String::new();
    let mut valid = true;
    let mut omit = HashSet::new();
    let mut cards = HashMap::new();
    walk_with_ancestors(root, |node, path| {
        if !valid || node.kind() == "comment" || omit.remove(&node.start_byte()) {
            return false;
        }
        let parent = path.last().map(Node::kind);
        let text = &source[node.byte_range()];
        let field = |name: &str| {
            node.child_by_field_name(name)
                .map(|n| &source[n.byte_range()])
        };
        valid = match node.kind() {
            "source_file" => return true,
            "object_declaration" => {
                parts(node).len() == 4
                    && node.child_by_field_name("id").is_some()
                    && node.child_by_field_name("name").is_some()
                    && node.child_by_field_name("kind").is_some_and(|kind| {
                        matches!(
                            key(&source[kind.byte_range()]).as_str(),
                            "codeunit" | "page" | "permissionset"
                        )
                    })
            }
            "namespace_or_using_declaration" => true,
            _ if parent == Some("source_file") => false,
            "directive"
            | "inactive_code"
            | "braced_block"
            | "with_statement"
            | "legacy_local_incomplete_procedure_pair"
            | "event_declaration"
            | "event_procedure_declaration"
            | "index_suffix" => false,
            // page_section has already validated the entire header. Only the
            // numeric argument list can be nested directly inside that header.
            "parenthesized_block" => {
                parent == Some("object_section")
                    || (parent == Some("parenthesized_block")
                        && path
                            .iter()
                            .rev()
                            .nth(1)
                            .is_some_and(|n| n.kind() == "object_section")
                        && numeric_arguments(node, source))
            }
            "bracketed_block" => {
                // Only strict lowering proves the selector and every set member.
                // Keep index suffixes, attributes and typed fallback excluded.
                (parent == Some("type_reference")
                    && matches!(parts(node).as_slice(), [n] if n.kind() == "integer"))
                    || (strict
                        && parent == Some("primary_expression")
                        && path.iter().any(|n| n.kind() == "begin_end_block")
                        && bytecode::Program::integer_set(text).is_some())
            }
            "object_section" => page_section(node, source, &mut cards),
            "property_assignment" => omit_translation_notes(node, source, &mut omit),
            "label_property" => {
                if field("name").is_some_and(|name| name.eq_ignore_ascii_case("Comment")) {
                    return false;
                }
                matches!(parts(node).as_slice(), [_, _, op, _] if &source[op.byte_range()] == "=")
            }
            // The editor scanner can swallow a whole expression (including
            // comments and unbound names) into one opaque signed label.
            "signed_case_label" => text.strip_prefix('-').is_some_and(|n| {
                let digits = n.trim();
                !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
            }),
            "regular_variable_declaration" | "parameter" | "label_declaration" => {
                field("sep") == Some(":") && field("assign").is_none()
            }
            "procedure_declaration" | "trigger_declaration" => {
                matches!(field("returns"), None | Some(":"))
            }
            "unary_operator" => matches!(text.to_ascii_lowercase().as_str(), "-" | "+" | "not"),
            "binary_operator" => matches!(
                text.to_ascii_lowercase().as_str(),
                "+" | "-"
                    | "*"
                    | "/"
                    | "div"
                    | "mod"
                    | "and"
                    | "or"
                    | "xor"
                    | "in"
                    | "is"
                    | "as"
                    | ".."
                    | "="
                    | "<>"
                    | "<"
                    | ">"
                    | "<="
                    | ">="
                    | ":="
                    | "+="
                    | "-="
                    | "*="
                    | "/="
            ),
            _ => true,
        };
        if !valid || node.child_count() != 0 || text.is_empty() {
            return valid;
        }
        if !matches!(
            node.kind(),
            "string" | "verbatim_string" | "quoted_identifier"
        ) && (text.contains("/*") || text.contains("//"))
        {
            valid = false;
            return false;
        }
        if !matches!(node.kind(), "string" | "verbatim_string") {
            names.reserved.insert(key(text));
        }
        if !out.is_empty()
            && !out.ends_with(['\n', '(', '[', '.'])
            && !matches!(text, ";" | "," | ")" | "]" | "." | "(" | "[" | ":")
        {
            out.push(' ');
        }
        out.push_str(text);
        if matches!(text, ";" | "{" | "}") {
            out.push('\n');
        }
        false
    });
    valid.then_some(out).ok_or_else(|| UNSUPPORTED.into())
}

struct Routine<'a> {
    block: Node<'a>,
    vars: Option<Node<'a>>,
}

fn routines(root: Node<'_>) -> Result<Vec<Routine<'_>>, String> {
    let mut result = Vec::new();
    let mut valid = true;
    walk_with_ancestors(root, |node, _| {
        if !matches!(node.kind(), "procedure_declaration" | "trigger_declaration") {
            return true;
        }
        let mut cursor = node.walk();
        let mut vars = None;
        let mut block = None;
        for child in node.named_children(&mut cursor) {
            match child.kind() {
                "var_section" | "empty_var_section" => vars = Some(child),
                "begin_end_block" => block = Some(child),
                _ => {}
            }
        }
        if let Some(block) = block {
            result.push(Routine { block, vars });
        } else {
            valid = false;
        }
        false
    });
    valid.then_some(result).ok_or_else(|| UNSUPPORTED.into())
}

// Resolve on the clean tree so local renaming cannot erase a shadow.
fn round_shadows(root: Node, source: &str) -> HashSet<usize> {
    let mut shadows = HashSet::new();
    super::helpers::declarations(root, source, |scope, _, name| {
        if name == "round" {
            shadows.insert(scope.id());
        }
    });
    shadows
}

fn rename(source: &str, root: Node, names: &mut Names) -> Result<(String, Vec<bool>), String> {
    let mut edits = Vec::new();
    let shadows = round_shadows(root, source);
    let mut allow_round = Vec::new();
    for routine in routines(root)? {
        allow_round.push(!binding::ancestors(routine.block).any(|n| shadows.contains(&n.id())));
        let Some(vars) = routine.vars else { continue };
        let mut locals = HashMap::new();
        let mut safe = true;
        walk_with_ancestors(vars, |node, _| {
            if matches!(
                node.kind(),
                "regular_variable_declaration" | "label_declaration"
            ) {
                let mut cursor = node.walk();
                for name in node.children_by_field_name("name", &mut cursor) {
                    let replacement = names.fresh();
                    let old = key(&source[name.byte_range()]);
                    safe &= locals.insert(old, replacement.clone()).is_none();
                    edits.push((name.byte_range(), replacement));
                }
                return false;
            }
            true
        });
        walk_with_ancestors(routine.block, |node, _| {
            if !binding::is_identifier_occurrence(node) {
                return true;
            }
            if binding::is_bare_use(node, source.as_bytes()) && !binding::is_call(node) {
                let Some(name) = super::helpers::reference_key(&source[node.byte_range()]) else {
                    return false;
                };
                if let Some(new) = locals.get(&name) {
                    safe &= binding::field_argument(node, source.as_bytes()).is_none();
                    edits.push((node.byte_range(), new.clone()));
                }
            }
            false
        });
        if !safe {
            return Err(AMBIGUOUS.into());
        }
    }
    let mut out = String::new();
    let mut start = 0;
    for (range, new) in edits {
        out.push_str(&source[start..range.start]);
        out.push_str(&new);
        start = range.end;
    }
    out.push_str(&source[start..]);
    Ok((out, allow_round))
}

#[derive(Default)]
pub(super) struct ProcedureCounts {
    pub bytecode: usize,
    pub typed: usize,
}

pub(super) fn compile_unit(
    source: &str,
    counts: &mut ProcedureCounts,
    require_bytecode: bool,
) -> Result<String, String> {
    let mut names = Names::default();
    let clean = tokens(
        parse(source)?.root_node(),
        source,
        &mut names,
        require_bytecode,
    )?;
    if clean.is_empty() {
        return Ok(clean);
    }
    const STRICT: &str = "A procedure or trigger requires inspectable AL expressions. The bytecode-only build was stopped.";
    let original = parse(&clean)?;
    let root = original.root_node();
    let links = if require_bytecode {
        let blocks: Vec<_> = routines(root)?.iter().map(|r| r.block).collect();
        Some(super::helpers::resolve(root, &clean, &blocks).ok_or(STRICT)?)
    } else {
        None
    };
    let (renamed, allow_round) = rename(&clean, root, &mut names)?;
    let tree = parse(&renamed)?;
    // Renaming changes byte offsets but must preserve the order of routines.
    let routines = routines(tree.root_node())?;
    if routines.len() != allow_round.len() {
        return Err(AMBIGUOUS.into());
    }
    let strict = if let Some(links) = links {
        let blocks: Vec<_> = routines.iter().map(|r| r.block).collect();
        Some(super::helpers::prepare(&blocks, &renamed, &links, &allow_round).ok_or(STRICT)?)
    } else {
        None
    };
    let mut out = String::new();
    let mut start = 0;
    for (i, routine) in routines.into_iter().enumerate() {
        let pc = names.fresh();
        out.push_str(&renamed[start..routine.block.start_byte()]);
        if routine.vars.is_none() {
            out.push_str("var ");
        }
        out.push_str(&format!("{pc}: Integer;\n"));
        // Numeric routines can use the portable instruction set. A routine
        // requiring other AL expressions must be explicitly allowed below.
        let mut allocate = |ty| names.temporary(ty);
        let numeric = match &strict {
            Some(programs) => bytecode::emit(&programs[i], &pc, &mut allocate),
            None => bytecode::compile(routine.block, &renamed, &pc, allow_round[i], &mut allocate),
        };
        if let Some((decls, program)) = numeric {
            counts.bytecode += 1;
            out.push_str(&decls);
            out.push_str(&program);
        } else {
            if require_bytecode {
                return Err(STRICT.into());
            }
            counts.typed += 1;
            out.push_str(&super::lower::lower(routine.block, &renamed, &pc)?);
        }
        start = routine.block.end_byte();
    }
    out.push_str(&renamed[start..]);
    parse(&out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile(source: &str) -> Result<String, String> {
        compile_unit(source, &mut ProcedureCounts::default(), false)
    }

    #[test]
    fn boolean_literals_never_bind_to_numeric_storage() {
        for (ty, result, body) in [
            ("Integer", "Integer", "exit(TrUe)"),
            ("Integer", "Integer", "exit(1 + FaLsE)"),
            ("Integer", "Integer", "TrUe := 1; exit(0)"),
            (
                "Integer",
                "Integer",
                "for FaLsE := 1 to 2 do exit(1); exit(0)",
            ),
            (
                "Integer",
                "Integer",
                "while TrUe <> FaLsE do exit(1); exit(0)",
            ),
            ("Integer", "Integer", "repeat exit(1) until TrUe = FaLsE"),
            ("Decimal", "Decimal", "exit(Round(TrUe, FaLsE))"),
            ("Decimal", "Decimal", "exit(Adjust(TrUe))"),
            ("Decimal", "Decimal", "exit(TrUe * FaLsE)"),
            ("Integer", "Boolean", "exit(TrUe = FaLsE)"),
            (
                "Decimal",
                "Boolean",
                "if TrUe = FaLsE then exit(TrUe <> FaLsE)",
            ),
        ] {
            for local in [false, true] {
                let (params, vars) = if local {
                    ("", r#"var "True", "False": TYPE;"#)
                } else {
                    (r#""True": TYPE; "False": TYPE"#, "")
                };
                let unit = format!(
                    r#"codeunit 50100 Probe {{
                    procedure Score({params}): {result} {vars} begin {body}; end;
                    local procedure Adjust(A: TYPE): TYPE begin exit(A); end;
                }}"#
                )
                .replace("TYPE", ty);
                assert!(
                    compile_unit(&unit, &mut ProcedureCounts::default(), true).is_err(),
                    "{unit}"
                );
                // Boolean predicates do not support locals, even when quoted.
                if !local || result != "Boolean" {
                    let quoted = unit
                        .replace("TrUe", r#""TrUe""#)
                        .replace("FaLsE", r#""FaLsE""#);
                    compile_unit(&quoted, &mut ProcedureCounts::default(), true)
                        .unwrap_or_else(|e| panic!("{quoted}: {e}"));
                }
                let mut counts = ProcedureCounts::default();
                let mixed = compile_unit(&unit, &mut counts, false);
                if body.starts_with("for ") {
                    // Typed lowering has no counted loop fallback.
                    assert!(mixed.unwrap_err().contains("for_statement"));
                    continue;
                }
                let generated = mixed.unwrap();
                assert_eq!(counts.typed, 1, "{unit}");
                for literal in ["TrUe", "FaLsE"] {
                    assert_eq!(
                        generated.matches(literal).count(),
                        body.matches(literal).count(),
                        "{unit}"
                    );
                }
            }
        }
    }

    #[test]
    fn decimal_round_only_observes_declarations_in_scope() {
        let score = "procedure Score(A: Decimal): Decimal begin exit(Round(A, 0.01)); end;";
        let source = format!(
            "codeunit 50100 Probe {{
                {score}
                procedure Other(\"Round\": Decimal): Decimal begin exit(0); end;
                procedure More(): Decimal var Round: Decimal; begin exit(Round); end;
            }}
            codeunit 50101 Different {{
                procedure Round(A: Decimal; B: Decimal): Decimal begin exit(A + B); end;
            }}"
        );
        let mut counts = ProcedureCounts::default();
        compile_unit(&source, &mut counts, true).unwrap();
        assert_eq!((counts.bytecode, counts.typed), (4, 0));
        for unit in [
            format!("codeunit 50100 Probe {{ var \"Round\": Decimal; {score} }}"),
            format!(
                "codeunit 50100 Probe {{ {} }}",
                score.replace("(A: Decimal)", "(A: Decimal; Round: Decimal)")
            ),
            format!(
                "codeunit 50100 Probe {{ {} }}",
                score.replace("begin", "var Round: Decimal; begin")
            ),
        ] {
            let reason = compile_unit(&unit, &mut ProcedureCounts::default(), true).unwrap_err();
            assert!(reason.contains("inspectable"), "{unit}: {reason}");
        }
    }

    #[test]
    fn decimal_round_requires_an_unambiguous_builtin_and_explicit_precision() {
        let source = |call: &str, extra: &str| {
            format!(
                "codeunit 50100 Probe {{
            procedure Score(A: Decimal): Decimal begin exit({call}); end;
            {extra}
        }}"
            )
        };
        for (call, extra) in [
            ("Round(A)", ""),
            ("Round(A, 0.01, '?')", ""),
            ("Round(A, 0.01, A)", ""),
            ("Round(A, 0.01, '=', 1)", ""),
            ("Other.Round(A, 0.01)", ""),
            ("\"Round\"(A, 0.01)", ""),
            ("Round(A, 0.01)", "local procedure \"rOuNd\"(A: Decimal; B: Decimal): Decimal begin exit(A + B); end;"),
        ] {
            let unit = source(call, extra);
            let reason = compile_unit(&unit, &mut ProcedureCounts::default(), true).unwrap_err();
            assert!(reason.contains("inspectable"), "{unit}: {reason}");
            let mut counts = ProcedureCounts::default();
            compile_unit(&unit, &mut counts, false).unwrap();
            assert_eq!(counts.typed, 1, "{unit}");
        }
    }

    #[test]
    fn decimal_temporaries_do_not_renumber_following_integer_code() {
        let source = "codeunit 50100 Probe {
            procedure Rate(zrtd1: Decimal): Decimal begin exit(zrtd1); end;
            procedure CountIt(N: Integer): Integer begin exit(N); end;
        }";
        // A call forces the original typed path for the first routine.
        let baseline = compile(&source.replace("exit(zrtd1)", "exit(Abs(zrtd1))")).unwrap();
        let compiled = compile(source).unwrap();
        let suffix = |code: String| code.split_once("procedure CountIt").unwrap().1.to_owned();
        assert!(compiled.contains("] of Decimal;"));
        assert!(!compiled.contains("zrtd1: array["));
        assert_eq!(suffix(compiled), suffix(baseline));
    }

    #[test]
    fn regenerates_signatures_and_strips_comment_subtrees() {
        let source = r#"/// <summary>private docs</summary>
            codeunit 50100 Sample {
                procedure Add(A: Integer; B: Integer): Integer
                begin // private line
                    exit(A /* private block */ + B);
                end;
            }"#;
        let out = compile(source).unwrap();
        assert!(out.contains("procedure Add(A: Integer;"));
        assert!(!out.contains("private"));
        assert!(out.contains("var zrt1: Integer;"));
        assert!(!out.contains("begin exit(A + B);"));
        assert_eq!(compile("// private").unwrap(), "");
        assert_eq!(compile("").unwrap(), "");
    }

    #[test]
    fn strict_card_preserves_display_calls_and_omits_private_notes() {
        let source = r#"page 50102 "Calculation Card" {
            PageType = Card;
            Editable = false;
            layout { area(Content) { group(Results) {
                field(ComputedValue; Engine.Score(/* PrivateArgument */ 7)) {
                    ApplicationArea = All;
                    Caption = 'Value', Comment = 'PrivateTranslation';
                    ToolTip = 'Calculated value', Locked = true, MaxLength = 40;
                    Visible = true;
                }
                field(GrossAmount; engine.Price(3, 19.95, 20)) {}
                field(BelowLimit; Engine.AtLimit(9.99, 10)) {}
                field(Existing; ExistingValue) {}
            } } }
            /// <summary>PrivateDocumentation</summary>
            var Engine: Codeunit "Calculation Engine"; ExistingValue: Integer;
        }"#;
        let mut counts = ProcedureCounts::default();
        let out = compile_unit(source, &mut counts, true).unwrap();
        assert_eq!((counts.bytecode, counts.typed), (0, 0));
        for expected in [
            "Engine.Score(7)",
            "engine.Price(3, 19.95, 20)",
            "Engine.AtLimit(9.99, 10)",
            "ExistingValue)",
            "ApplicationArea = All;",
            "Caption = 'Value';",
            "ToolTip = 'Calculated value', Locked = true, MaxLength = 40;",
            "Visible = true;",
            "Editable = false;",
        ] {
            assert!(out.contains(expected), "{expected}");
        }
        assert!(!out.contains("Private"));
        assert_eq!(compile_unit(&out, &mut counts, true).unwrap(), out);
    }

    #[test]
    fn card_calls_reject_other_expressions_and_uncertain_receivers() {
        let card = "page 50102 P { PageType = Card; layout { area(Content) {
            field(Result; Engine.Score(7)) { Caption = 'PrivateMarker'; }
        } } var Engine: Codeunit Calc; }";
        let reject = |source: String| {
            for strict in [false, true] {
                let err =
                    compile_unit(&source, &mut ProcedureCounts::default(), strict).unwrap_err();
                assert!(!err.contains("PrivateMarker"));
            }
        };
        for expr in [
            "Engine.Score()",
            "Engine.Score(-7)",
            "Engine.Score(7L)",
            "Engine.Score(1 + 2)",
            "Engine.Score(7,)",
            "Engine.Score(1,,2)",
            "Engine.Score(1 2)",
            "Engine.Score(1;2)",
            "Engine.Score('PrivateMarker')",
            "Engine.Score(PrivateMarker)",
            "Engine.Score((7))",
            "Engine.Score(Other.Get(1))",
            "Engine.Score(7).Next(1)",
            "Engine.Score(7) + 1",
            "Engine.Score(7, Comment = 'PrivateMarker')",
            "Engine::Score(7)",
            "Engine+Score(7)",
            "Other.Score(7)",
            "Engine.Score(7)(8)",
            "Engine.Score(7 /* PrivateMarker */ 8)",
        ] {
            reject(card.replace("Engine.Score(7)", expr));
        }
        for vars in [
            "",
            "Engine: Integer;",
            "Engine: Codeunit;",
            "Engine: Codeunit 50100;",
            "Engine: Codeunit Calc; ENGINE: Codeunit Other;",
            "Engine: Codeunit Calc; \"engine\": Integer;",
            "Engine: Codeunit Calc; procedure Engine(): Integer begin exit(1); end;",
        ] {
            reject(card.replace("Engine: Codeunit Calc;", vars));
        }
        reject(card.replace(
            "var Engine: Codeunit Calc;",
            "local procedure Probe() var Engine: Codeunit Calc; begin end;",
        ));
        reject(card.replace("Engine", "Rec"));
        reject(card.replace("PageType = Card;", ""));
        reject(card.replace("Card;", "List;"));
        reject(card.replace("Card;", "Card; SourceTable = Other;"));
        reject(card.replace("Card;", "Card; PageType = List;"));
        reject(card.replace("layout", "actions"));
        reject(card.replace("area(Content)", "area(FactBoxes)"));
        reject(card.replace("field(Result;", "group(Result;"));
        reject(card.replace("Caption =", "SourceExpr = Other; Caption ="));
        reject(card.replace("Caption =", "SourceExpression = Other; Caption ="));
        reject(card.replace("Caption =", "Visible = PrivateMargin > 20; Caption ="));
        reject(card.replace(
            "var Engine: Codeunit Calc;",
            "var Other: Codeunit Calc; [Probe(Other.Score(1 + 2))] Engine: Codeunit Calc;",
        ));
        reject(card.replace(
            "var Engine: Codeunit Calc;",
            "var Other: Codeunit Calc; [Probe(Other.Score(1))] Engine: Codeunit Calc;",
        ));
        reject(card.replace("Caption =", "Visible = PrivateMargin; Caption ="));
        reject(card.replace(
            "Caption =",
            "Caption = 'x', Locked = PrivateMargin; Caption =",
        ));
        reject(
            card.replace("var Engine: Codeunit Calc;", "")
                + " codeunit 50103 Other { var Engine: Codeunit Calc; }",
        );
    }

    #[test]
    fn keeps_member_names_literals_and_page_references() {
        let out = compile(
            r#"namespace Acme.Sample;
            page 50102 "Fixture Page" {
                PageType = Card;
                layout { area(content) { field(Result; ResultText) { ApplicationArea = All; } } }
                trigger OnOpenPage()
                var Calc: Codeunit "Fixture Engine"; Score: Integer;
                begin
                    score := CALC.Score(7);
                    ResultText := Format(Score) + 'it''s // still /* literal */';
                end;
                var ResultText: Text;
            }
            permissionset 50103 "Fixture Role" {
                Assignable = true;
                Permissions = codeunit "Fixture Engine" = X, page "Fixture Page" = X;
            }"#,
        )
        .unwrap();
        assert!(out.contains("zrt1.Score(7)"));
        assert!(out.contains("Format(zrt2)"));
        assert!(out.contains("'it''s // still /* literal */'"));
        assert!(out.contains("ResultText: Text"));
        assert!(!out.contains("Calc:"));
    }

    #[test]
    fn scopes_grouped_locals_and_avoids_quoted_collisions() {
        let out = compile(
            r#"codeunit 50100 Sample {
            procedure One("ZRT1": Integer): Integer
            var "Local Name", Other: Integer;
            begin "LOCAL NAME" := "ZRT1"; Other := "Local Name"; exit(Other); end;
            local procedure Two(Other: Integer): Integer begin exit(Other); end;
        }"#,
        )
        .unwrap();
        assert!(out.contains("zrt2, zrt3: Integer"));
        assert!(!out.contains("Local Name"));
        assert!(out.contains("Two(Other: Integer)"));
        assert!(out.contains("zrt4: Integer;"));
        assert!(out.contains("zrt5: Integer;"));
    }

    #[test]
    fn nested_branches_keep_calls_distinct_from_variables() {
        let out = compile(
            r#"codeunit 50100 Example {
            procedure Score(Input: Integer): Integer
            var Bonus: Integer;
            begin
                if Input > 0 then begin
                    if Input < 10 then Bonus := Bonus(Input) else Bonus := 10;
                end else Bonus := 0;
                exit(Bonus);
            end;
            local procedure Bonus(Value: Integer): Integer begin exit(Value + 1); end;
        }"#,
        )
        .unwrap();
        assert!(out.contains("zrt1 := Bonus(Input)"));
        assert!(out.contains("exit(zrt1)"));
        assert_eq!(out.matches("while ").count(), 2);
        assert!(out.contains("local procedure Bonus(Value: Integer)"));
    }

    #[test]
    fn rejects_recovery_directives_and_ambiguous_bindings_without_echoing_input() {
        for source in [
            "privateMarker",
            "codeunit 50100 C privateMarker {}",
            "page 50100 P { layout { area(Content) { field(Name; privateMarker + 1) {} } } }",
            "#if privateMarker\ncodeunit 50100 C {}\n#endif",
            "codeunit 50100 C { procedure privateMarker() }",
            "codeunit 50100 C { trigger OnRun() var privateMarker: Integer; begin with Rec do privateMarker := 1; end; }",
            "codeunit 50100 C { trigger OnRun() var privateMarker: Integer; begin Rec.SetRange(privateMarker, 1); end; }",
        ] {
            assert!(!compile(source).unwrap_err().contains("privateMarker"));
        }
    }
}
