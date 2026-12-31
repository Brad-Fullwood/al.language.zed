//! Make-procedure-local source action.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use al_syntax::IdentifierText;
use url::Url;

use super::single_edit_ws;
#[cfg(test)]
use super::Range;
use super::{CodeActionEntry, CodeActionKind, TextEdit};
use crate::queries::rename::interface_family;
use al_workspace::Workspace;

/// File-backed buffers override the index. An untitled buffer has no path
/// to put in that map, so check it here and return None on a possible call.
fn other_open_documents(
    workspace: &Workspace,
    current_uri: &Url,
    proc_name: &str,
) -> Option<HashMap<PathBuf, Arc<String>>> {
    let mut open = HashMap::new();
    for uri in workspace.documents.open_uris() {
        if &uri == current_uri {
            continue;
        }
        let text = workspace.documents.get_text_arc(&uri)?;
        if let Ok(path) = uri.to_file_path() {
            if !al_workspace::is_virtual_package_file(&path) {
                open.insert(path, text);
            }
        } else if contains_identifier_ignore_ascii_case(text.as_bytes(), proc_name.as_bytes()) {
            return None;
        }
    }
    Some(open)
}

/// Scan the open documents and the other workspace files for an identifier
/// matching `proc_name`. Returns on the first match. Any other file containing
/// the literal identifier (including bare calls, case-insensitive)
/// counts as an external caller, including same-name procedures in unrelated
/// objects, since withholding the action is better than breaking a call.
fn external_caller_exists(
    workspace: &Workspace,
    current_uri: &Url,
    open: &HashMap<PathBuf, Arc<String>>,
    proc_name: &str,
) -> bool {
    let current_path = current_uri.to_file_path().ok();
    let needle = proc_name.as_bytes();
    let filter = crate::queries::identifier_prefilter(workspace, proc_name);
    let contains_caller = |text: &str| {
        filter.as_ref().is_none_or(|f| f.is_match(text.as_bytes()))
            && contains_identifier_ignore_ascii_case(text.as_bytes(), needle)
    };
    for text in open.values() {
        if al_project::cancel::cancelled() || contains_caller(text) {
            return true;
        }
    }
    for entry in workspace.file_index.files.iter() {
        // A newer request for the document took over. Counting a caller
        // withholds the refactor, the safe answer for a result nobody reads.
        if al_project::cancel::cancelled() {
            return true;
        }
        if current_path.as_ref().is_some_and(|p| entry.key() == p) || open.contains_key(entry.key())
        {
            continue;
        }
        if contains_caller(entry.value()) {
            return true;
        }
    }
    false
}

/// Whether `object` reaches its procedure `proc_name` in a way that needs the
/// procedure to be accessible from outside: through a variable, `Rec` or a
/// `with`. The compiler accepts only a plain call and `this.` for a local one.
fn object_calls_through_an_instance(
    workspace: &Workspace,
    object: tree_sitter::Node<'_>,
    source: &[u8],
    proc_name: &str,
) -> bool {
    let instance_call = |node: tree_sitter::Node<'_>| match node.kind() {
        "with_statement" => {
            contains_identifier_ignore_ascii_case(&source[node.byte_range()], proc_name.as_bytes())
        }
        "member_suffix" | "member_call_suffix" => {
            node.child_by_field_name("member")
                .and_then(|member| al_syntax::node_text_clean(member, source))
                .is_some_and(|member| member.is_identifier(proc_name))
                && !std::iter::successors(node.prev_sibling(), |n| n.prev_sibling())
                    .find(|n| n.kind() != "comment")
                    .and_then(|receiver| receiver.utf8_text(source).ok())
                    .is_some_and(|receiver| receiver.eq_ignore_ascii_case("this"))
        }
        _ => false,
    };
    // A cursor move on a public procedure used to walk every node in the
    // object. Use the same literal filter as the cross-file scan, then
    // check the actual syntax at each hit. Overlaps matter for quoted names.
    let walk = || !al_syntax::walk_tree_until(object, &mut |n| !instance_call(n));
    let Some(filter) = crate::queries::identifier_prefilter(workspace, proc_name) else {
        return walk();
    };
    for (index, hit) in filter
        .matcher
        .find_overlapping_iter(&source[object.byte_range()])
        .enumerate()
    {
        if al_project::cancel::cancelled() {
            return true;
        }
        // Bound repeated tree lookups for common substrings and short names.
        if index >= 64 {
            return walk();
        }
        let start = object.start_byte() + hit.start();
        let end = object.start_byte() + hit.end();
        let Some(node) = object.descendant_for_byte_range(start, end) else {
            return walk();
        };
        if std::iter::successors(Some(node), |n| n.parent())
            .take_while(|n| *n != object)
            .any(instance_call)
        {
            return true;
        }
    }
    false
}

/// Whether `haystack` contains `needle` as a whole identifier, comparing
/// ASCII case-insensitively. Escaped names and Unicode are looked up
/// with [`al_syntax::contains_identifier`].
///
/// Called for every indexed file on every `textDocument/codeAction` request,
/// which editors fire as the cursor moves. Lowercasing each file first — as
/// this used to — allocated a fresh copy of the whole workspace source per
/// cursor move. This reads the indexed bytes in place.
///
/// A match must not be part of a longer identifier (`Foo` inside `FooBar`).
/// It deliberately does *not* also require a following `(`: AL lets a
/// parameterless procedure be called bare (`Helper;`), and demanding parens
/// missed those callers, letting "make local" break them. Over-detecting only
/// withholds the refactor, which is the safe direction for a guard.
pub(in crate::queries) fn contains_identifier_ignore_ascii_case(
    haystack: &[u8],
    needle: &[u8],
) -> bool {
    if !needle.is_ascii() || needle.contains(&b'"') {
        return match (std::str::from_utf8(haystack), std::str::from_utf8(needle)) {
            (Ok(haystack), Ok(needle)) => al_syntax::contains_identifier(haystack, needle),
            _ => true,
        };
    }
    let is_ident = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let Some(&first) = needle.first() else {
        return false;
    };
    let first = first.to_ascii_lowercase();
    let Some(last_start) = haystack.len().checked_sub(needle.len()) else {
        return false;
    };
    for start in 0..=last_start {
        if haystack[start].to_ascii_lowercase() != first {
            continue;
        }
        if start > 0 && is_ident(haystack[start - 1]) {
            continue;
        }
        let end = start + needle.len();
        if haystack.get(end).copied().is_some_and(is_ident) {
            continue;
        }
        if haystack[start..end]
            .iter()
            .zip(needle)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            return true;
        }
    }
    false
}

/// The declaration's member modifiers and its `procedure`/`function` keyword.
///
/// The grammar puts `repeat($.attribute)` inside `procedure_declaration`, so
/// the node starts at the first attribute, which may sit lines above the
/// signature and may itself contain the word "procedure" — an event name such
/// as `'OnAfterPostProcedure'`. Reading the keyword node instead of searching
/// the declaration's first line for a substring is the only way to get the
/// span that actually holds the keyword.
///
/// `None` for an `event procedure` declaration: `local` cannot be spliced in
/// front of `event` and this action has no rule for where it would go.
fn signature_keywords(
    declaration: tree_sitter::Node<'_>,
) -> Option<(
    Vec<(&'static str, tree_sitter::Node<'_>)>,
    tree_sitter::Node<'_>,
)> {
    let mut inner = declaration;
    let mut cursor = declaration.walk();
    if let Some(event) = declaration
        .children(&mut cursor)
        .find(|child| child.kind() == "event_procedure_declaration")
    {
        inner = event;
    }

    let mut modifiers = Vec::new();
    let mut cursor = inner.walk();
    for child in inner.children(&mut cursor) {
        let kind = match child.kind() {
            "member_modifier" => child.child(0).map_or("member_modifier", |k| k.kind()),
            other => other,
        };
        match kind {
            "kw_local"
            | "kw_internal"
            | "kw_protected"
            | "kw_withevents"
            | "kw_runonclient"
            | "kw_securityfiltering"
            | "kw_suppressdispose" => modifiers.push((kind, child)),
            "kw_event" => return None,
            "kw_procedure" | "kw_function" => return Some((modifiers, child)),
            _ => {}
        }
    }
    None
}

/// [`source_action_make_local_in`] with the document's current text and tree, for tests.
#[cfg(test)]
pub(super) fn source_action_make_local(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    range: Range,
) -> Option<CodeActionEntry> {
    let (_, tree) = al_source::parsing::get_or_parse(&workspace.documents, uri)?;
    let cursor = super::ActionCursor::at(text, range.start)?;
    source_action_make_local_in(workspace, uri, text, &tree, cursor.point)
}

/// Offer to add `local` to a procedure that the compiler accepts as local and
/// that nothing outside its object calls.
pub(super) fn source_action_make_local_in(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
    point: tree_sitter::Point,
) -> Option<CodeActionEntry> {
    let root = tree.root_node();
    let mut node = root.descendant_for_point_range(point, point)?;

    loop {
        if node.kind() == "procedure_declaration" {
            break;
        }
        if node.kind() == "trigger_declaration" {
            return None;
        }
        node = node.parent()?;
    }

    let (modifiers, keyword) = signature_keywords(node)?;
    if modifiers.iter().any(|(kind, _)| *kind == "kw_local") {
        return None;
    }
    // `internal`/`protected` are access modifiers that cannot coexist with
    // `local`; replace them rather than prepending.
    let replace_from = modifiers
        .iter()
        .find(|(kind, _)| matches!(*kind, "kw_internal" | "kw_protected"))
        .map_or(keyword, |(_, node)| *node);

    let mut object = node;
    while object.kind() != "object_declaration" {
        object = object.parent()?;
    }
    let source = text.as_bytes();
    let keyword_is = |keyword: &str| {
        object
            .child_by_field_name("kind")
            .and_then(|kind| kind.utf8_text(source).ok())
            .is_some_and(|kind| kind.eq_ignore_ascii_case(keyword))
    };
    if keyword_is("interface") || keyword_is("controladdin") {
        return None;
    }
    if crate::queries::tests::procedure_attributes(node)
        .iter()
        .any(|attribute| {
            // A web service calls this entry point without any AL call site.
            attribute
                .child_by_field_name("name")
                .and_then(|name| name.utf8_text(source).ok())
                .is_some_and(|name| name.eq_ignore_ascii_case("ServiceEnabled"))
                || attribute
                    .utf8_text(source)
                    .is_ok_and(crate::queries::tests::is_framework_invoked_attribute)
        })
    {
        return None;
    }

    let proc_name = node
        .child_by_field_name("name")
        .and_then(|n| n.utf8_text(source).ok())
        .map(|s| s.unquote_identifier().into_owned())?;
    if object_calls_through_an_instance(workspace, object, source, &proc_name) {
        return None;
    }
    let outside_object = [&source[..object.start_byte()], &source[object.end_byte()..]];
    if outside_object
        .iter()
        .any(|part| contains_identifier_ignore_ascii_case(part, proc_name.as_bytes()))
    {
        return None;
    }
    let open = other_open_documents(workspace, uri, &proc_name)?;
    if external_caller_exists(workspace, uri, &open, &proc_name) {
        return None;
    }
    let parameters = al_syntax::procedure_info(node, source)?.parameters.len();
    if interface_family::may_implement_interface_method(
        workspace,
        (uri, text, tree),
        &open,
        object,
        &proc_name,
        parameters,
    ) {
        return None;
    }

    let span = tree_sitter::Range {
        start_byte: replace_from.start_byte(),
        start_point: replace_from.start_position(),
        end_byte: keyword.end_byte(),
        end_point: keyword.end_position(),
    };
    // `function` is a legacy spelling the grammar still accepts; echo whatever
    // the source used instead of rewriting it to `procedure`.
    let keyword_text = keyword.utf8_text(text.as_bytes()).ok()?;

    let edit = TextEdit {
        range: al_syntax::ts_range_to_syntax(&span, source).into(),
        new_text: format!("local {keyword_text}"),
    };

    Some(CodeActionEntry {
        title: "Make procedure local".to_string(),
        kind: CodeActionKind::Refactor,
        edit: Some(single_edit_ws(uri, vec![edit])),
        is_preferred: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queries::code_actions::source_actions;
    use al_workspace::Workspace;
    use url::Url;

    fn open_doc(ws: &al_workspace::Workspace, uri: &url::Url, al_code: &str) {
        ws.documents.open(uri.clone(), al_code.to_string()).unwrap();
    }

    #[test]
    fn make_local_offered_for_procedure() {
        let ws = Workspace::new();
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure InternalHelper()
    begin
        Message('helper');
    end;
}
"#;
        let uri = Url::parse("file:///test/MakeLocal.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 2,
                character: 4,
            },
            end: super::super::Position {
                line: 2,
                character: 4,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let local_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("local"))
            .collect();

        assert!(
            !local_actions.is_empty(),
            "Should offer 'Make local' action"
        );
        let edit = local_actions[0].edit.as_ref().expect("should have edit");
        let (_, edits) = &edit.changes[0];
        assert!(edits[0].new_text.contains("local"), "Should insert 'local'");
    }

    #[test]
    fn make_local_not_offered_when_already_local() {
        let ws = Workspace::new();
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    local procedure InternalHelper()
    begin
        Message('helper');
    end;
}
"#;
        let uri = Url::parse("file:///test/MakeLocal.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 2,
                character: 10,
            },
            end: super::super::Position {
                line: 2,
                character: 10,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let local_actions: Vec<_> = actions
            .iter()
            .filter(|a| a.title.contains("Make procedure local"))
            .collect();

        assert!(
            local_actions.is_empty(),
            "Should NOT offer when already local"
        );
    }

    /// A newer code action request for the document stops the caller scan,
    /// which then withholds the refactor.
    #[test]
    fn a_cancelled_caller_scan_stops_and_withholds_make_local() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/MakeLocalCancelled.al").unwrap();
        for index in 0..3 {
            ws.file_index.add_file(
                std::path::PathBuf::from(format!("/test/Other{index}.al")),
                format!("codeunit {} Other{index} {{ }}", 50200 + index),
            );
        }
        assert!(!external_caller_exists(
            &ws,
            &uri,
            &HashMap::new(),
            "UniquelyNamedHelperABC"
        ));
        let flag = al_project::cancel::CancelFlag::default();
        flag.cancel();
        assert!(al_project::cancel::run_with(&flag, || {
            external_caller_exists(&ws, &uri, &HashMap::new(), "UniquelyNamedHelperABC")
        }));
    }

    #[test]
    fn make_local_offered_when_no_external_callers() {
        let ws = Workspace::new();
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure UniquelyNamedHelperABC()
    begin
        Message('helper');
    end;

    procedure Caller()
    begin
        UniquelyNamedHelperABC();
    end;
}
"#;
        let uri = Url::parse("file:///test/MakeLocalNoExt.al").unwrap();
        open_doc(&ws, &uri, al_code);
        // Add this same file to the file_index so external_caller_exists
        // can see it and (correctly) skip it as the current file.
        ws.file_index
            .add_file(uri.to_file_path().unwrap(), al_code.to_string());

        let range = Range {
            start: super::super::Position {
                line: 2,
                character: 4,
            },
            end: super::super::Position {
                line: 2,
                character: 4,
            },
        };
        let actions = source_actions(&ws, &uri, range);
        assert!(
            actions.iter().any(|a| a.title == "Make procedure local"),
            "should be offered when no external callers"
        );
    }

    #[test]
    fn make_local_not_offered_when_external_caller_exists() {
        let ws = Workspace::new();
        let helper_code = r#"codeunit 50100 "My Codeunit"
{
    procedure UniquelyNamedHelperXYZ()
    begin
        Message('helper');
    end;
}
"#;
        let caller_code = r#"codeunit 50101 "Other Codeunit"
{
    procedure DoStuff()
    begin
        UniquelyNamedHelperXYZ();
    end;
}
"#;
        let helper_uri = Url::parse("file:///test/Helper.al").unwrap();
        let caller_uri = Url::parse("file:///test/Caller.al").unwrap();
        open_doc(&ws, &helper_uri, helper_code);
        ws.file_index
            .add_file(helper_uri.to_file_path().unwrap(), helper_code.to_string());
        ws.file_index
            .add_file(caller_uri.to_file_path().unwrap(), caller_code.to_string());

        let range = Range {
            start: super::super::Position {
                line: 2,
                character: 4,
            },
            end: super::super::Position {
                line: 2,
                character: 4,
            },
        };
        let actions = source_actions(&ws, &helper_uri, range);
        assert!(
            !actions.iter().any(|a| a.title == "Make procedure local"),
            "external caller in another file must suppress the action"
        );
    }

    #[test]
    fn repeated_requests_share_only_the_matcher_for_the_current_workspace_and_name() {
        use crate::queries::identifier_prefilter;
        let ws = Workspace::new();
        let first = identifier_prefilter(&ws, "ComputeInvoiceTotal").unwrap();
        let same = identifier_prefilter(&ws, "computeINVOICEtotal").unwrap();
        assert!(Arc::ptr_eq(&first, &same));
        let other = identifier_prefilter(&Workspace::new(), "ComputeInvoiceTotal").unwrap();
        assert!(!Arc::ptr_eq(&first, &other));
        let next = identifier_prefilter(&ws, "PostInvoice").unwrap();
        assert!(next.is_match(b"posting.POSTinvoice();"));
        assert!(!next.is_match(b"ComputeInvoiceTotal();"));
        assert!(first.is_match(b"ComputeInvoiceTotal();"));
    }

    #[test]
    fn the_caller_filter_preserves_case_boundaries_and_name_escapes() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/Current.al").unwrap();
        let other = std::path::PathBuf::from("/test/Other.al");
        let has_caller = |name, source: &str| {
            ws.file_index.add_file(other.clone(), source.to_string());
            external_caller_exists(&ws, &uri, &HashMap::new(), name)
        };
        assert!(!has_caller("Post", "Posting(); Post_2(); TryPost();"));
        assert!(has_caller("Post", "Posting.pOsT;"));
        assert!(has_caller("Übersicht", "Other.übersicht();"));
        assert!(has_caller("Post [A+B]", "Other.\"POST [a+b]\"();"));
        assert!(has_caller("Don't Post", "Other.\"DON'T post\"();"));
        assert!(has_caller(r#"Post "Now""#, r#"Other."POST ""Now"""();"#));
    }

    /// The scan replaced a lowercase-the-whole-file pass; it has to answer the
    /// same question, including the identifier boundaries and non-ASCII bytes
    /// it must leave alone.
    #[test]
    fn identifier_scan_matches_whole_identifiers_case_insensitively() {
        let hit = |haystack: &str, needle: &str| {
            contains_identifier_ignore_ascii_case(haystack.as_bytes(), needle.as_bytes())
        };

        assert!(hit("    Helper();", "Helper"));
        assert!(hit("    helper;", "Helper"), "bare parameterless call");
        assert!(hit("HELPER", "Helper"), "match at the very end of the text");
        assert!(hit("x := Rec.Helper();", "helper"));

        assert!(!hit("    HelperBar();", "Helper"), "longer identifier");
        assert!(!hit("    MyHelper();", "Helper"), "longer identifier");
        assert!(!hit("    My_Helper();", "Helper"), "underscore continues");
        assert!(!hit("    Help();", "Helper"), "needle longer than the text");
        assert!(!hit("", "Helper"));
        assert!(!hit("Helper", ""), "an empty needle matches nothing");
        // A multi-byte character next to the match is not an ASCII identifier
        // byte, so the occurrence still counts.
        assert!(hit("Ü Helper Ü", "Helper"));
    }

    fn make_local_action(al_code: &str, uri_str: &str, line: u32) -> Option<CodeActionEntry> {
        let ws = Workspace::new();
        let uri = Url::parse(uri_str).unwrap();
        open_doc(&ws, &uri, al_code);
        ws.file_index
            .add_file(uri.to_file_path().unwrap(), al_code.to_string());
        let range = Range {
            start: super::super::Position { line, character: 4 },
            end: super::super::Position { line, character: 4 },
        };
        source_action_make_local(&ws, &uri, al_code, range)
    }

    /// `internal local procedure` is not a valid modifier combination.
    #[test]
    fn make_local_replaces_internal_instead_of_producing_internal_local() {
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    internal procedure UniquelyNamedInternalHelperQ()
    begin
        Message('helper');
    end;
}
"#;
        let action =
            make_local_action(al_code, "file:///test/MakeLocalInternal.al", 2).expect("offered");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            &action,
            "make_local internal",
        );
        assert!(
            !updated.contains("internal local"),
            "must not emit an invalid modifier combination: {updated}"
        );
        assert!(
            updated.contains("    local procedure UniquelyNamedInternalHelperQ()"),
            "{updated}"
        );
    }

    /// A trailing comment mentioning "local " used to falsely suppress the action.
    #[test]
    fn make_local_offered_when_a_comment_mentions_local() {
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure UniquelyNamedCommentHelperQ() // local helper, not yet local
    begin
        Message('helper');
    end;
}
"#;
        let action = make_local_action(al_code, "file:///test/MakeLocalComment.al", 2)
            .expect("a comment must not suppress the action");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            &action,
            "make_local comment",
        );
        assert!(
            updated.contains("local procedure UniquelyNamedCommentHelperQ()"),
            "{updated}"
        );
    }

    /// The grammar puts `repeat($.attribute)` inside `procedure_declaration`,
    /// so the declaration's start row is the attribute line. Searching that
    /// line for "procedure" hits the word inside the event name.
    #[test]
    fn make_local_edits_the_procedure_line_not_an_attribute_that_contains_the_word() {
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Sales-Post", 'OnAfterPostProcedure', '', false, false)]
    procedure UniquelyNamedAttributedHelperQ()
    begin
        Message('helper');
    end;
}
"#;
        let action = make_local_action(al_code, "file:///test/MakeLocalAttr.al", 3)
            .expect("an attributed procedure must still be offered the action");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            &action,
            "make_local attributed",
        );
        assert!(
            updated.contains("'OnAfterPostProcedure'"),
            "the attribute must be left alone: {updated}"
        );
        assert!(
            updated.contains("    local procedure UniquelyNamedAttributedHelperQ()"),
            "{updated}"
        );
    }

    /// An attribute without the word "procedure" made the substring search
    /// return `None`, so the action was never offered.
    #[test]
    fn make_local_offered_on_a_procedure_whose_attribute_lacks_the_keyword() {
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    [NonDebuggable]
    internal procedure UniquelyNamedNonDebuggableHelperQ()
    begin
        Message('helper');
    end;
}
"#;
        let action =
            make_local_action(al_code, "file:///test/MakeLocalNonDebug.al", 3).expect("offered");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            &action,
            "make_local nondebuggable",
        );
        assert!(updated.contains("    [NonDebuggable]"), "{updated}");
        assert!(
            updated.contains("    local procedure UniquelyNamedNonDebuggableHelperQ()"),
            "{updated}"
        );
    }

    /// A `local` modifier on an attributed procedure sits on a different line
    /// from the declaration's start row.
    #[test]
    fn make_local_not_offered_on_an_attributed_procedure_that_is_already_local() {
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    [Obsolete('Use the other procedure instead', '25.0')]
    local procedure UniquelyNamedObsoleteHelperQ()
    begin
        Message('helper');
    end;
}
"#;
        assert!(
            make_local_action(al_code, "file:///test/MakeLocalObsolete.al", 3).is_none(),
            "already local"
        );
    }

    #[test]
    fn make_local_edit_reparses_cleanly() {
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure UniquelyNamedPlainHelperQ()
    begin
        Message('helper');
    end;
}
"#;
        let action =
            make_local_action(al_code, "file:///test/MakeLocalApply.al", 2).expect("offered");
        let updated = super::super::test_support::assert_action_applies_cleanly(
            al_code,
            &action,
            "make_local",
        );
        assert!(updated.contains("local procedure"), "{updated}");
    }

    fn at_line(line: u32) -> Range {
        let at = super::super::Position { line, character: 4 };
        Range { start: at, end: at }
    }

    /// Whether the action is offered for the procedure named `procedure` in
    /// the open document `target`, with `others` as the rest of the project.
    fn offered(ws: &Workspace, target: &str, procedure: &str) -> bool {
        let uri = Url::parse("file:///test/Target.al").unwrap();
        open_doc(ws, &uri, target);
        ws.file_index
            .add_file(uri.to_file_path().unwrap(), target.to_string());
        let line = target
            .lines()
            .position(|line| line.contains(&format!("procedure {procedure}(")))
            .expect("the declaration is in the source");
        source_actions(ws, &uri, at_line(line as u32))
            .iter()
            .any(|action| action.title == "Make procedure local")
    }

    fn index(ws: &Workspace, name: &str, text: &str) {
        ws.file_index
            .add_file(format!("/test/{name}").into(), text.to_string());
    }

    /// The test framework calls these, and the compiler refuses `local` on
    /// them (AL0245).
    #[test]
    fn make_local_is_withheld_for_test_and_handler_methods() {
        let source = r#"codeunit 50102 "Total Tests"
{
    Subtype = Test;

    [Test]
    [HandlerFunctions('MyMessage')]
    procedure VerifyTotal()
    begin
    end;

    [MessageHandler]
    procedure MyMessage(Msg: Text[1024])
    begin
    end;

    // The confirm dialog of the posting run.
    [Scope('OnPrem')]
    [ConfirmHandler]
    internal procedure MyConfirm(Question: Text[1024]; var Reply: Boolean)
    begin
    end;

    procedure PlainHelper()
    begin
    end;
}
"#;
        for withheld in ["VerifyTotal", "MyMessage", "MyConfirm"] {
            assert!(!offered(&Workspace::new(), source, withheld), "{withheld}");
        }
        assert!(offered(&Workspace::new(), source, "PlainHelper"));
    }

    const IMPLEMENTATION: &str = r#"codeunit 50103 Impl implements IDemo
{
    procedure CountDemo(): Integer
    begin
    end;

    procedure CountDemo(Filter: Text): Integer
    begin
    end;

    procedure NotInTheInterface()
    begin
    end;
}
"#;

    const INTERFACE: &str = "interface IDemo\n{\n    procedure CountDemo(): Integer\n}\n";

    /// A local procedure cannot implement an interface member (AL0582).
    #[test]
    fn make_local_is_withheld_for_the_members_an_interface_requires() {
        let same_file = format!("{INTERFACE}{IMPLEMENTATION}");
        let at = same_file.find("codeunit").unwrap();
        let uri = Url::parse("file:///test/Both.al").unwrap();
        let ws = Workspace::new();
        open_doc(&ws, &uri, &same_file);
        let line = same_file[..at].lines().count() as u32 + 2;
        assert!(
            !source_actions(&ws, &uri, at_line(line))
                .iter()
                .any(|action| action.title == "Make procedure local"),
            "interface in the same file"
        );

        let ws = Workspace::new();
        index(&ws, "IDemo.al", INTERFACE);
        assert!(!offered(&ws, IMPLEMENTATION, "CountDemo"), "another file");
        assert!(offered(&ws, IMPLEMENTATION, "NotInTheInterface"));
    }

    /// The compiler accepts `local` on an overload that has other parameters
    /// than the interface member.
    #[test]
    fn make_local_is_offered_for_an_overload_the_interface_does_not_have() {
        let ws = Workspace::new();
        index(
            &ws,
            "IDemo.al",
            "interface IDemo { procedure Unrelated(); procedure Refresh(Id: Integer) }",
        );
        let source = "codeunit 50103 Impl implements IDemo\n{\n\
                      \x20   procedure Refresh()\n    begin\n    end;\n}\n";
        // The name also appears in the interface file, which counts as a
        // possible caller.
        assert!(!offered(&ws, source, "Refresh"));

        let ws = Workspace::new();
        ws.symbols
            .add_entries(&[interface_symbol("IDemo", None, vec![method("Refresh", 1)])]);
        assert!(offered(&ws, source, "Refresh"));
        let ws = Workspace::new();
        ws.symbols
            .add_entries(&[interface_symbol("IDemo", None, vec![method("Refresh", 0)])]);
        assert!(!offered(&ws, source, "Refresh"));
    }

    fn method(name: &str, parameters: usize) -> al_symbols::MethodSymbol {
        al_symbols::MethodSymbol {
            name: name.to_string(),
            parameters: (0..parameters)
                .map(|index| al_symbols::ParameterSymbol {
                    name: format!("P{index}"),
                    type_name: "Integer".to_string(),
                    is_var: false,
                })
                .collect(),
            return_type: None,
            attributes: Vec::new(),
            is_local: false,
            is_internal: false,
            is_protected: false,
        }
    }

    fn interface_symbol(
        name: &str,
        extends: Option<&str>,
        methods: Vec<al_symbols::MethodSymbol>,
    ) -> al_symbols::SymbolEntry {
        al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Interface,
            name: name.to_string(),
            extends: extends.map(str::to_string),
            methods,
            package: "Vendor_Contracts_1.0.0.0".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn make_local_checks_each_package_interface_across_commas_and_comments() {
        for interfaces in ["IFoo, IBar", "IFoo /* first */, /* second */ IBar"] {
            let ws = Workspace::new();
            ws.symbols.add_entries(&[
                interface_symbol("IFoo", None, vec![method("FirstRequired", 0)]),
                interface_symbol("IBar", None, vec![method("SecondRequired", 0)]),
            ]);
            let source = format!(
                "codeunit 50100 Worker implements {interfaces}
{{
    procedure FirstRequired()
    begin
    end;

    procedure SecondRequired()
    begin
    end;

    procedure PrivateHelper()
    begin
    end;
}}"
            );
            assert!(!offered(&ws, &source, "FirstRequired"), "{interfaces}");
            assert!(!offered(&ws, &source, "SecondRequired"), "{interfaces}");
            assert!(offered(&ws, &source, "PrivateHelper"), "{interfaces}");
        }
    }

    /// A member can come from an interface the implemented one extends, and
    /// either can come from a package.
    #[test]
    fn make_local_is_withheld_for_a_member_of_an_extended_interface() {
        let source = IMPLEMENTATION.replace("IDemo", "IDerived");

        let ws = Workspace::new();
        ws.symbols.add_entries(&[
            interface_symbol("IBase", None, vec![method("CountDemo", 0)]),
            interface_symbol("IDerived", Some("IBase"), vec![]),
        ]);
        assert!(!offered(&ws, &source, "CountDemo"), "both from a package");
        assert!(offered(&ws, &source, "NotInTheInterface"));

        let ws = Workspace::new();
        index(&ws, "IDerived.al", "interface IDerived extends IBase { }");
        ws.symbols.add_entries(&[interface_symbol(
            "IBase",
            None,
            vec![method("CountDemo", 0)],
        )]);
        assert!(!offered(&ws, &source, "CountDemo"), "base from a package");
        assert!(offered(&ws, &source, "NotInTheInterface"));
    }

    /// The members of an interface that cannot be found are unknown, so no
    /// procedure of the object is known to be free of it.
    #[test]
    fn make_local_is_withheld_when_an_implemented_interface_cannot_be_read() {
        assert!(!offered(
            &Workspace::new(),
            IMPLEMENTATION,
            "NotInTheInterface"
        ));
        let ws = Workspace::new();
        index(&ws, "IDemo.al", "interface IDemo extends IMissing { }");
        assert!(!offered(&ws, IMPLEMENTATION, "NotInTheInterface"));
        let ws = Workspace::new();
        index(&ws, "IDemo.al", "interface IDemo { procedure ( }");
        assert!(!offered(&ws, IMPLEMENTATION, "NotInTheInterface"));
    }

    /// Only the members of a codeunit, table, page and the like can be local:
    /// AL0732 in an interface and AL0415 in a control add-in.
    #[test]
    fn make_local_is_withheld_for_the_members_of_an_interface_or_control_addin() {
        assert!(!offered(&Workspace::new(), INTERFACE, "CountDemo"));
        assert!(!offered(
            &Workspace::new(),
            "controladdin Chart\n{\n    procedure Draw(Data: Text);\n}\n",
            "Draw"
        ));
    }

    /// A call from another object of the same file stops compiling (AL0161).
    #[test]
    fn make_local_is_withheld_when_another_object_of_the_file_calls_the_procedure() {
        let source = r#"codeunit 50105 "First Caller"
{
    procedure CallBefore()
    var
        Foo: Codeunit Foo;
    begin
        Foo.ActBefore();
    end;
}
codeunit 50104 Foo
{
    procedure ActBefore()
    begin
    end;

    procedure ActNow()
    begin
    end;

    procedure CalledInside()
    begin
    end;

    trigger OnRun()
    begin
        CalledInside();
        this.CalledInside();
    end;
}
codeunit 50106 "Second Caller"
{
    procedure CallAfter()
    var
        Foo: Codeunit Foo;
    begin
        Foo.ActNow();
    end;
}
"#;
        assert!(!offered(&Workspace::new(), source, "ActBefore"));
        assert!(!offered(&Workspace::new(), source, "ActNow"));
        assert!(offered(&Workspace::new(), source, "CalledInside"));
        assert!(offered(&Workspace::new(), source, "CallAfter"));
    }

    /// A local procedure cannot be called through a variable, also from
    /// inside its own object (AL0161).
    #[test]
    fn make_local_is_withheld_when_the_object_calls_it_through_another_instance() {
        let source = r#"table 50104 Foo
{
    procedure CalledOnOther()
    begin
    end;

    procedure "Called On Rec"()
    begin
    end;

    procedure CalledInWith()
    begin
    end;

    procedure CalledPlain()
    begin
    end;

    trigger OnInsert()
    var
        Other: Record Foo;
    begin
        Other.CalledOnOther();
        Rec."Called On Rec"();
        with Other do
            CalledInWith();
        // Other.CalledPlain()
        CalledPlain();
        this.CalledPlain();
    end;
}
"#;
        assert!(!offered(&Workspace::new(), source, "CalledOnOther"));
        assert!(!offered(&Workspace::new(), source, "\"Called On Rec\""));
        assert!(!offered(&Workspace::new(), source, "CalledInWith"));
        assert!(offered(&Workspace::new(), source, "CalledPlain"));
    }

    #[test]
    fn make_local_checks_untitled_buffers_for_bare_quoted_calls() {
        let source = r#"codeunit 50100 Worker
{
    procedure "Post ""Now"""()
    begin
    end;
}"#;
        let name = r#""Post ""Now""""#;
        let caller = Url::parse("untitled:Untitled-1").unwrap();
        let ws = Workspace::new();
        open_doc(
            &ws,
            &caller,
            r#"codeunit 50101 Caller { trigger OnRun() var W: Codeunit Worker;
                begin W."POST ""NOW"""; end; }"#,
        );
        assert!(!offered(&ws, source, name));
        open_doc(&ws, &caller, "codeunit 50101 Caller {}");
        assert!(offered(&ws, source, name));
    }

    #[test]
    fn make_local_ignores_comments_between_this_and_the_member() {
        let source = "codeunit 50100 Worker\n{\n    procedure ActNow()\n    begin\n    end;\n\
                      trigger OnRun() var Other: Codeunit Worker; begin this /* self */.ActNow(); end; }";
        assert!(offered(&Workspace::new(), source, "ActNow"));
        assert!(!offered(
            &Workspace::new(),
            &source.replace("this", "Other"),
            "ActNow"
        ));
    }

    #[test]
    fn make_local_preserves_service_entry_points() {
        let source = "codeunit 50100 Worker\n{\n    [serviceEnabled]\n    procedure ActNow()\n    begin\n    end;\n}";
        assert!(!offered(&Workspace::new(), source, "ActNow"));
        let ordinary = source.replace("[serviceEnabled]", "[Obsolete('ServiceEnabled', '1.0')]");
        assert!(offered(&Workspace::new(), &ordinary, "ActNow"));
    }

    #[test]
    fn make_local_checks_member_calls_even_after_many_unrelated_hits() {
        let repeated = "        // Repeat Repeat Repeat Repeat\n".repeat(40);
        let source = format!(
            r#"codeunit 50100 Worker
{{
    procedure RepeatJob()
    begin
    end;

    trigger OnRun()
    var
        Other: Codeunit Worker;
    begin
{repeated}        Other.RepeatJob;
    end;
}}
"#
        );
        let ws = Workspace::new();
        for text in [source.clone(), source.replace("Repeat ", "RepeatJob ")] {
            assert!(!offered(&ws, &text, "RepeatJob"));
            assert!(offered(
                &ws,
                &text.replace("Other.RepeatJob;", "this.RepeatJob;"),
                "RepeatJob"
            ));
        }
    }

    #[test]
    fn make_local_respects_escaped_calls_in_other_objects_and_with_blocks() {
        let target = r#"codeunit 50100 Worker
{
    procedure "Post ""Now"""()
    begin
    end;
"#;
        let caller = r#"    trigger OnRun()
    var
        Other: Codeunit Worker;
    begin
        with Other do
            "POST ""Now"""();
    end;
}
"#;
        let other = caller.replace("with Other do\n            ", "Other.");
        let name = r#""Post ""Now""""#;
        let ws = Workspace::new();
        assert!(!offered(&ws, &format!("{target}{caller}"), name));
        assert!(!offered(
            &ws,
            &format!("{target}}}\ncodeunit 50101 Client\n{{\n{other}"),
            name
        ));
        assert!(offered(&ws, &format!("{target}}}"), name));
    }

    /// An open document is read as the editor has it, not as it was saved.
    #[test]
    fn make_local_reads_the_unsaved_text_of_other_documents() {
        let source = "codeunit 50104 Foo\n{\n    procedure ActNow()\n    begin\n    end;\n}\n";
        let calling = "codeunit 50105 Caller { trigger OnRun() var Foo: Codeunit Foo; \
                       begin Foo.ActNow(); end; }";
        let idle = "codeunit 50105 Caller { }";
        let caller = Url::parse("file:///test/Caller.al").unwrap();

        let ws = Workspace::new();
        index(&ws, "Caller.al", idle);
        assert!(offered(&ws, source, "ActNow"));
        open_doc(&ws, &caller, calling);
        assert!(!offered(&ws, source, "ActNow"), "unsaved new caller");

        let ws = Workspace::new();
        index(&ws, "Caller.al", calling);
        assert!(!offered(&ws, source, "ActNow"));
        open_doc(&ws, &caller, idle);
        assert!(offered(&ws, source, "ActNow"), "unsaved removal");

        let ws = Workspace::new();
        index(&ws, "IDemo.al", "interface IDemo { }");
        assert!(offered(&ws, IMPLEMENTATION, "CountDemo"));
        open_doc(
            &ws,
            &Url::parse("file:///test/IDemo.al").unwrap(),
            INTERFACE,
        );
        assert!(!offered(&ws, IMPLEMENTATION, "CountDemo"), "unsaved member");
    }

    /// `local` is valid on both, and the platform still raises the event and
    /// calls the subscriber.
    #[test]
    fn make_local_stays_offered_for_event_publishers_and_subscribers() {
        let source = r#"codeunit 50104 Foo
{
    [IntegrationEvent(false, false)]
    procedure OnDone()
    begin
    end;

    [EventSubscriber(ObjectType::Codeunit, Codeunit::Foo, 'OnDone', '', false, false)]
    procedure HandleDone()
    begin
    end;
}
"#;
        assert!(offered(&Workspace::new(), source, "OnDone"));
        assert!(offered(&Workspace::new(), source, "HandleDone"));
    }
}
