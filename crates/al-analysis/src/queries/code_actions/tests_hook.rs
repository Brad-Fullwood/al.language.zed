//! A hook that runs between the document read of a code action request and
//! its producers, and the tests that use it to change the document there.

use std::cell::RefCell;

use al_workspace::Workspace;
use url::Url;

use super::super::{Position, Range};
use super::source_actions;

type Hook = Box<dyn Fn(&Workspace, &Url)>;

thread_local! {
    static AFTER_READ: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

/// Called by `source_actions_filtered` right after it read the document.
pub(super) fn after_read(workspace: &Workspace, uri: &Url) {
    AFTER_READ.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook(workspace, uri);
        }
    });
}

const CHAIN: &str = r#"codeunit 50100 "My Codeunit"
{
    procedure DoStuff(x: Integer)
    begin
        if x = 1 then
            Message('one')
        else if x = 2 then
            Message('two')
        else if x = 3 then
            Message('three');
    end;
}
"#;

fn at(line: u32, character: u32) -> Range {
    let position = Position { line, character };
    Range {
        start: position,
        end: position,
    }
}

/// The edit of the "Convert to case" action, as (start line, end line, new text).
fn case_edit(workspace: &Workspace, uri: &Url, range: Range) -> Option<(u32, u32, String)> {
    let actions = source_actions(workspace, uri, range);
    let action = actions
        .iter()
        .find(|action| action.title.contains("Convert to case"))?;
    let (_, edits) = &action.edit.as_ref()?.changes[0];
    Some((
        edits[0].range.start.line,
        edits[0].range.end.line,
        edits[0].new_text.clone(),
    ))
}

/// An edit that lands after the request read the document does not reach
/// the producers: the action is computed on the text that was read, and its
/// range is a range of that text.
#[test]
fn code_actions_use_the_text_and_tree_of_one_read() {
    let ws = Workspace::new();
    let uri = Url::parse("file:///test/IfCase.al").unwrap();
    ws.documents.open(uri.clone(), CHAIN.to_string()).unwrap();
    AFTER_READ.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|workspace: &Workspace, uri: &Url| {
            let moved = format!("// one\n// two\n// three\n{CHAIN}");
            workspace
                .documents
                .replace_or_open(uri.clone(), moved)
                .unwrap();
        }));
    });
    let edit = case_edit(&ws, &uri, at(4, 8));
    AFTER_READ.with(|hook| *hook.borrow_mut() = None);
    let (start, end, text) = edit.expect("the action is computed on the text read");
    assert_eq!((start, end), (4, 9));
    assert!(text.contains("case x of"), "{text}");
}

/// A cursor after characters of two UTF-16 units each still lands on the
/// `if`: the column is converted to bytes on the text that was read.
#[test]
fn a_code_action_after_wide_characters_on_the_line_is_offered() {
    let ws = Workspace::new();
    let uri = Url::parse("file:///test/IfCaseWide.al").unwrap();
    let text = CHAIN.replace(
        "        if x = 1 then",
        "        /* \u{1F600}\u{1F600}\u{1F600} */ if x = 1 then",
    );
    ws.documents.open(uri.clone(), text.clone()).unwrap();
    let line = text.lines().nth(4).unwrap();
    let byte = line.find("if x").unwrap();
    let character = line[..byte].encode_utf16().count() as u32;
    let (start, _, new_text) = case_edit(&ws, &uri, at(4, character)).expect("offered at the `if`");
    assert_eq!(start, 4);
    assert!(new_text.contains("case x of"), "{new_text}");
}
