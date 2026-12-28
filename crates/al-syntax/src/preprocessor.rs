//! Preprocessor conditions the grammar evaluates differently from alc.

use crate::types::SyntaxRange;
use std::collections::HashSet;
use tree_sitter::Tree;

/// The scanner keeps this many symbols from `app.json`.
const MAX_PROJECT_SYMBOLS: usize = 128;
/// The scanner keeps this many distinct `#define`/`#undef` names per file.
const MAX_FILE_SYMBOLS: usize = 24;
/// The scanner ignores a `#define`/`#undef` of a longer name.
const MAX_FILE_SYMBOL_LEN: usize = 31;

/// The lower-case keyword of a directive line and what follows it.
pub(crate) fn directive_parts(directive: &str) -> (String, &str) {
    let rest = directive.trim().trim_start_matches('#').trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(rest.len());
    (rest[..end].to_ascii_lowercase(), &rest[end..])
}

/// The last active `#pragma implicitwith` preceding the object header.
/// alc applies one setting to the entire object, including its triggers.
/// A directive in the body can still affect a subsequent object.
pub(crate) fn implicit_with_override(
    tree: &Tree,
    source: &[u8],
    header: usize,
    symbols: impl FnOnce() -> std::sync::Arc<[String]>,
) -> Option<bool> {
    let prefix = source.get(..header)?;
    if !prefix.contains(&b'#') {
        return None;
    }
    let root = tree.root_node();
    let mut conditions = String::new();
    let mut modes = Vec::new();
    let mut conditional = false;
    for (byte, _) in std::str::from_utf8(prefix).ok()?.match_indices('#') {
        let Some(node) = root.descendant_for_byte_range(byte, byte + 1) else {
            continue;
        };
        if node.kind() != "directive" || node.start_byte() != byte {
            continue;
        }
        let raw = node.utf8_text(source).ok()?;
        let (word, rest) = directive_parts(raw);
        match word.as_str() {
            "pragma" => {
                let mut args = rest.split("//").next()?.split_ascii_whitespace();
                if !args
                    .next()
                    .is_some_and(|key| key.eq_ignore_ascii_case("implicitwith"))
                {
                    continue;
                }
                let mode = match args
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "enable" => Some(true),
                    "disable" => Some(false),
                    "restore" => None,
                    _ => continue,
                };
                modes.push((conditions.len(), mode));
                conditions.push_str("codeunit 1 Marker {}\n");
            }
            "if" | "elif" | "else" | "endif" | "define" | "undef" => {
                conditional |= word == "if";
                conditions.push_str(raw);
                conditions.push('\n');
            }
            _ => {}
        }
    }
    let &(_, last) = modes.last()?;
    if !conditional {
        return last;
    }
    // The scanner exposes directive nodes even inside disabled branches.
    // Reuse its #if evaluator on just the directives, with a declaration for
    // each switch. Only active declarations survive in the resulting tree.
    let active = crate::parser::AlParser::parse_editor_tree(&conditions, &symbols(), None);
    let mut cursor = active.walk();
    let last_byte = active
        .root_node()
        .named_children(&mut cursor)
        .filter(|node| node.kind() == "object_declaration")
        .last()?
        .start_byte();
    modes.into_iter().find(|(byte, _)| *byte == last_byte)?.1
}

/// Whether `text` defines or undefines a preprocessor symbol.
pub fn defines_symbols(text: &str) -> bool {
    text.lines()
        .filter(|line| line.trim_start().starts_with('#'))
        .any(|line| matches!(directive_parts(line).0.as_str(), "define" | "undef"))
}

/// Directives in `tree` whose branch may differ from the one alc takes, with
/// the reason. alc compares symbols case-sensitively and has no limits on
/// their number, while the scanner ignores case and keeps a bounded list. A
/// caller that must agree with alc, such as a package build, stops on these.
///
/// `symbols` are the project's `preprocessorSymbols`, the ones `tree` was
/// parsed with.
pub fn ambiguous_directives<S: AsRef<str>>(
    tree: &Tree,
    text: &str,
    symbols: &[S],
) -> Vec<(SyntaxRange, String)> {
    let mut known: HashSet<&str> = symbols.iter().map(AsRef::as_ref).collect();
    let mut directives = Vec::new();
    crate::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() == "directive" {
            directives.push(node.range());
        }
    });
    let mut found = Vec::new();
    let mut file_symbols = HashSet::new();
    for range in directives {
        let (word, rest) = directive_parts(&text[range.start_byte..range.end_byte]);
        let mut report = |reason: String| {
            found.push((crate::ts_range_to_syntax(&range, text.as_bytes()), reason));
        };
        match word.as_str() {
            "if" | "elif" if symbols.len() > MAX_PROJECT_SYMBOLS => report(format!(
                "app.json declares {} preprocessorSymbols and only the first {MAX_PROJECT_SYMBOLS} are evaluated",
                symbols.len()
            )),
            "if" | "elif" | "define" | "undef" => {}
            _ => continue,
        }
        let condition = rest.split("//").next().unwrap_or(rest);
        for name in condition
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|name| !name.is_empty())
        {
            if let Some(other) = known
                .iter()
                .find(|other| **other != name && other.eq_ignore_ascii_case(name))
            {
                report(format!(
                    "preprocessor symbols '{name}' and '{other}' differ only in case. Microsoft's compiler treats them as two symbols, this parser as one"
                ));
            }
            if matches!(word.as_str(), "define" | "undef") {
                known.insert(name);
                if name.len() > MAX_FILE_SYMBOL_LEN {
                    report(format!(
                        "#{word} of '{name}' has no effect: the name is longer than {MAX_FILE_SYMBOL_LEN} characters"
                    ));
                } else if file_symbols.insert(name.to_ascii_lowercase())
                    && file_symbols.len() > MAX_FILE_SYMBOLS
                {
                    report(format!(
                        "#{word} of '{name}' has no effect: a file can define at most {MAX_FILE_SYMBOLS} symbols"
                    ));
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::AlParser;

    #[test]
    fn implicit_with_applies_at_the_header_and_respects_preprocessing() {
        let text = r#"page 50100 One {
#pragma implicitwith enable // applies to the following object
        }
page 50104 Later { }
 #PrAgMa   ImPlIcItWiTh    DiSaBlE  // only the active branch counts
#if MODERN
#pragma implicitwith enable
#endif
/*
#pragma implicitwith restore
*/
page 50101 Two { }
page 50102 Three { }
#pragma implicitwith restore
page 50103 Four { }
"#;
        for (symbols, enabled) in [(vec!["MODERN"], true), (vec![], false)] {
            let tree = AlParser::parse_quick_with_symbols(text, &symbols).tree;
            let root = tree.root_node();
            let mut cursor = root.walk();
            let modes: Vec<_> = root
                .children(&mut cursor)
                .filter(|node| node.kind() == "object_declaration")
                .map(|node| {
                    implicit_with_override(&tree, text.as_bytes(), node.start_byte(), || {
                        symbols.iter().map(|s| s.to_string()).collect()
                    })
                })
                .collect();
            assert_eq!(
                modes,
                [None, Some(true), Some(enabled), Some(enabled), None]
            );
        }
    }

    fn reasons(symbols: &[&str], text: &str) -> Vec<String> {
        let tree = AlParser::parse_quick_with_symbols(text, symbols).tree;
        ambiguous_directives(&tree, text, symbols)
            .into_iter()
            .map(|(range, reason)| format!("{}: {reason}", range.start.line))
            .collect()
    }

    #[test]
    fn symbols_that_differ_only_in_case_are_ambiguous() {
        let found = reasons(
            &["PICK"],
            "#if not (NOPE and Pick)\ncodeunit 1 A { }\n#endif\n",
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("0: ") && found[0].contains("'Pick' and 'PICK'"));
        let found = reasons(&[], "#define Local\n#if LOCAL\ncodeunit 1 A { }\n#endif\n");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("1: "));
    }

    #[test]
    fn symbols_past_the_scanner_limits_are_ambiguous() {
        let many: Vec<String> = (0..129).map(|i| format!("S{i}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(
            reasons(&many, "#if S128\ncodeunit 1 A { }\n#endif\n").len(),
            1
        );
        assert_eq!(reasons(&many, "codeunit 1 A { }\n").len(), 0);
        let long = format!("#define {}\ncodeunit 1 A {{ }}\n", "L".repeat(32));
        assert_eq!(reasons(&[], &long).len(), 1);
        let defines: String = (0..25).map(|i| format!("#define D{i}\n")).collect();
        assert_eq!(
            reasons(&[], &format!("{defines}codeunit 1 A {{ }}\n")).len(),
            1
        );
    }

    #[test]
    fn ordinary_conditions_are_not_ambiguous() {
        let text = "#region PICKONE pickone\n#define LOCAL\n#if PICKONE and not LOCAL // pickone\ncodeunit 1 A { }\n#elif NOPE or LOCAL\n#pragma warning disable AL0432\ncodeunit 2 B { }\n#endif\n#endregion\n";
        assert_eq!(reasons(&["PICKONE"], text), Vec::<String>::new());
    }
}
