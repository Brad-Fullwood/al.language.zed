//! Property test for `AlParser::parse_editor_tree` with a previous tree.
//!
//! Each case parses a generated AL file, then applies batches of random edits
//! (inserts, deletes and replacements at the start, middle and end, broken
//! fragments and their repair, `#if` regions, multi-byte text). After each
//! batch the tree reused from the previous version must equal a fresh parse of
//! the same text under the same preprocessor symbols: every node's kind, byte
//! range, points and error flags.
//!
//! Case count follows `PROPTEST_CASES` (default 64).

use al_syntax::AlParser;
use proptest::prelude::*;
use tree_sitter::Tree;

fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(64)
}

fn config() -> ProptestConfig {
    ProptestConfig {
        cases: cases(),
        ..ProptestConfig::default()
    }
}

const PIECES: &[&str] = &[
    "    procedure Run()\n    begin\n    end;\n",
    "    procedure \"Calc Total\"(Amount: Decimal): Decimal\n    var\n        X: Integer;\n    begin\n        X := 1;\n        exit(Amount * X);\n    end;\n",
    "#if CLEAN\n    procedure Old()\n    begin\n    end;\n#else\n    procedure New()\n    begin\n    end;\n#endif\n",
    "#if not DEBUG\n    trigger OnRun()\n    begin\n        Message('é € 😀');\n    end;\n#endif\n",
    "    // comment with ü\n",
    "    // éü©è€\n",
    "    /* block\n       comment */\n",
    "    [IntegrationEvent(false, false)]\n    local procedure OnBefore(var Handled: Boolean)\n    begin\n    end;\n",
];

const SNIPPETS: &[&str] = &[
    "",
    " ",
    "\n",
    ";",
    "begin",
    "end;",
    "procedure X()\n    begin\n    end;\n",
    "#if CLEAN\n",
    "#endif\n",
    "#else\n",
    "'",
    "\"",
    "(",
    ")",
    "Message('ü');",
    "😀",
    "€",
    "é",
    "è",
    "©",
    "ü",
    "var\n        Y: Text;\n",
    "    procedure Broken(\n",
    "if X then\n",
    "{",
    "}",
];

const SYMBOL_SETS: &[&[&str]] = &[&[], &["CLEAN"], &["DEBUG"], &["CLEAN", "DEBUG"]];

#[derive(Debug, Clone)]
enum Where {
    Start,
    End,
    Fraction(u16),
}

#[derive(Debug, Clone)]
enum Edit {
    Insert(Where, usize),
    Delete(Where, u8),
    Replace(Where, u8, usize),
}

fn place() -> impl Strategy<Value = Where> {
    prop_oneof![
        1 => Just(Where::Start),
        1 => Just(Where::End),
        4 => any::<u16>().prop_map(Where::Fraction),
    ]
}

fn edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        (place(), 0..SNIPPETS.len()).prop_map(|(w, s)| Edit::Insert(w, s)),
        (place(), 1u8..40).prop_map(|(w, n)| Edit::Delete(w, n)),
        (place(), 1u8..20, 0..SNIPPETS.len()).prop_map(|(w, n, s)| Edit::Replace(w, n, s)),
    ]
}

fn char_offset(text: &str, at: &Where) -> usize {
    let mut byte = match at {
        Where::Start => 0,
        Where::End => text.len(),
        Where::Fraction(f) => text.len() * usize::from(*f) / usize::from(u16::MAX),
    };
    while !text.is_char_boundary(byte) {
        byte -= 1;
    }
    byte
}

fn char_end(text: &str, start: usize, chars: u8) -> usize {
    text[start..]
        .char_indices()
        .nth(usize::from(chars))
        .map_or(text.len(), |(i, _)| start + i)
}

fn apply(text: &mut String, edit: &Edit) {
    match edit {
        Edit::Insert(w, s) => {
            let at = char_offset(text, w);
            text.insert_str(at, SNIPPETS[*s]);
        }
        Edit::Delete(w, n) => {
            let at = char_offset(text, w);
            let end = char_end(text, at, *n);
            text.replace_range(at..end, "");
        }
        Edit::Replace(w, n, s) => {
            let at = char_offset(text, w);
            let end = char_end(text, at, *n);
            text.replace_range(at..end, SNIPPETS[*s]);
        }
    }
}

fn source(pieces: &[usize]) -> String {
    let mut text = String::from("codeunit 50100 \"Prop Test\"\n{\n");
    for p in pieces {
        text.push_str(PIECES[*p]);
    }
    text.push_str("}\n");
    text
}

/// Every node in pre-order with its kind, ranges and error flags.
fn shape(tree: &Tree) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = tree.walk();
    loop {
        let n = cursor.node();
        out.push(format!(
            "{} {}..{} {:?}..{:?} err={} missing={} has_error={} field={:?}",
            n.kind(),
            n.start_byte(),
            n.end_byte(),
            n.start_position(),
            n.end_position(),
            n.is_error(),
            n.is_missing(),
            n.has_error(),
            cursor.field_name(),
        ));
        if cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return out;
            }
        }
    }
}

fn check(pieces: &[usize], symbols: &[&str], batches: &[Vec<Edit>]) -> Result<(), TestCaseError> {
    let mut text = source(pieces);
    let mut tree = AlParser::parse_editor_tree(&text, symbols, None);
    for batch in batches {
        let old = text.clone();
        for edit in batch {
            apply(&mut text, edit);
        }
        let reused = AlParser::parse_editor_tree(&text, symbols, Some((&old, tree)));
        let fresh = AlParser::parse_editor_tree(&text, symbols, None);
        prop_assert_eq!(
            reused.root_node().to_sexp(),
            fresh.root_node().to_sexp(),
            "sexp differs after {:?}\nold:\n{}\nnew:\n{}",
            batch,
            old,
            text
        );
        prop_assert_eq!(
            shape(&reused),
            shape(&fresh),
            "node ranges differ for\n{}",
            text
        );
        tree = reused;
    }
    Ok(())
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn reused_editor_tree_matches_a_fresh_parse(
        pieces in prop::collection::vec(0..PIECES.len(), 0..6),
        symbols in 0..SYMBOL_SETS.len(),
        batches in prop::collection::vec(prop::collection::vec(edit(), 1..4), 1..8),
    ) {
        check(&pieces, SYMBOL_SETS[symbols], &batches)?;
    }
}

/// A two-step edit that removes a `#if` line and then restores it, the case
/// where the scanner state stored in the reused tree is easiest to get wrong.
#[test]
fn removing_and_restoring_a_directive_matches_a_fresh_parse() {
    let batches = vec![
        vec![Edit::Delete(Where::Fraction(9000), 10)],
        vec![Edit::Insert(Where::Fraction(9000), 7)],
    ];
    for symbols in SYMBOL_SETS {
        check(&[2, 0, 3], symbols, &batches).unwrap();
    }
}
