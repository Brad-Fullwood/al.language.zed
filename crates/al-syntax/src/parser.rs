//! Tree-sitter parser wrapper for AL.

use tree_sitter::{InputEdit, Language, Parser, Point, Tree};

/// The AL grammar, from the canonical `tree-sitter-al` binding crate.
pub fn language() -> Language {
    tree_sitter_al::LANGUAGE.into()
}

/// A fingerprint of the grammar this build parses with: FNV-1a over the
/// grammar's node types and the sizes of its parse table.
///
/// Data derived from parse trees and written to disk records it, so a build
/// with a different grammar can tell the data was not made by its parser.
pub fn grammar_fingerprint() -> u64 {
    static FINGERPRINT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *FINGERPRINT.get_or_init(|| {
        let language = language();
        let mut hash: u64 = 0xcbf29ce484222325;
        let mut feed = |bytes: &[u8]| {
            for &byte in bytes {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x00000100000001b3);
            }
        };
        feed(tree_sitter_al::NODE_TYPES.as_bytes());
        for count in [
            language.abi_version(),
            language.node_kind_count(),
            language.parse_state_count(),
            language.field_count(),
        ] {
            feed(&(count as u64).to_le_bytes());
        }
        hash
    })
}

pub struct AlParser {
    parser: Parser,
}

pub struct ParseResult {
    pub tree: Tree,
    pub errors: Vec<SyntaxError>,
}

/// Only a change confined to a routine's executable block in both trees
/// can safely leave the compiler's answers for other files alone.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditScope {
    Body,
    Declarations,
}

#[derive(Debug, Clone)]
pub struct SyntaxError {
    pub message: String,
    pub range: tree_sitter::Range,
    /// The alc (Microsoft AL compiler) code when the condition matches one
    /// alc reports for the same source, see [`ALC_MISSING_SEMICOLON_CODE`].
    /// `None` means no alc equivalent is mapped, callers use their own code.
    pub code: Option<&'static str>,
}

/// alc code and message for a statement that is not terminated by `;`.
/// Both strings and the range rule below come from alc 18.1.43 errorlogs of
/// real mutated projects (journey-15), not from the documentation.
pub const ALC_MISSING_SEMICOLON_CODE: &str = "AL0111";
pub const ALC_MISSING_SEMICOLON_MESSAGE: &str =
    "Semicolon expected. Add a semicolon (;) to terminate the statement.";

/// alc code for an expected token that is absent (AL0104, "Syntax error, 'x' expected").
/// Code, message form and ranges come from alc 18.1.43 errorlogs (journey-15).
pub const ALC_EXPECTED_TOKEN_CODE: &str = "AL0104";

thread_local! {
    static PARSER: std::cell::RefCell<AlParser> = std::cell::RefCell::new(AlParser::new());
    static PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many full parses [`AlParser::parse`] has run on the calling thread.
/// For tests.
#[doc(hidden)]
pub fn parses_on_this_thread() -> usize {
    PARSES.with(std::cell::Cell::get)
}

impl AlParser {
    pub fn new() -> Self {
        let mut parser = Parser::new();
        parser
            .set_language(&language())
            .expect("Failed to set AL language");
        Self { parser }
    }

    fn parse_tree(&mut self, text: &str, previous: Option<&Tree>) -> Tree {
        if previous.is_none() {
            PARSES.with(|parses| parses.set(parses.get() + 1));
        }
        self.parser
            .parse(text, previous)
            .expect("tree-sitter parse must succeed without timeout or cancellation")
    }

    pub fn parse(&mut self, text: &str) -> ParseResult {
        let tree = self.parse_tree(text, None);
        let errors = collect_errors(&tree, text.as_bytes());
        ParseResult { tree, errors }
    }

    pub fn parse_incremental(&mut self, text: &str, old_tree: &Tree) -> ParseResult {
        let tree = self.parse_tree(text, Some(old_tree));
        let errors = collect_errors(&tree, text.as_bytes());
        ParseResult { tree, errors }
    }

    /// Parse only the tree needed to update the index. Diagnostics read errors
    /// from the cached tree later, after their debounce.
    ///
    /// `previous` is the preceding source and its tree, parsed with the same
    /// preprocessor symbols. A different symbol set requires a fresh parse.
    pub fn parse_editor_tree<S: AsRef<str>>(
        text: &str,
        symbols: &[S],
        previous: Option<(&str, Tree)>,
    ) -> Tree {
        match previous {
            Some((old, tree)) => Self::parse_editor_edit(text, symbols, old, tree).0,
            None => Self::editor_tree(text, symbols, None),
        }
    }

    fn editor_tree<S: AsRef<str>>(text: &str, symbols: &[S], tree: Option<&Tree>) -> Tree {
        tree_sitter_al::with_preprocessor_symbols(symbols, || {
            PARSER.with_borrow_mut(|parser| parser.parse_tree(text, tree))
        })
    }

    /// Use the same byte span for parsing, edit scope and moving diagnostics.
    /// Tree::changed_ranges alone misses same-shape changes such as a
    /// renamed public procedure with an equally long name.
    pub fn parse_editor_edit<S: AsRef<str>>(
        text: &str,
        symbols: &[S],
        old: &str,
        mut tree: Tree,
    ) -> (Tree, EditScope, InputEdit) {
        let edit = changed_span(old, text);
        let body = enclosing_body(&tree, old, edit.start_byte, edit.old_end_byte);
        let move_only = token_preserving_edit(&tree, old, text, &edit)
            .or_else(|| body.and_then(|_| padding_edit(&tree, old, text, &edit)));
        let tree = if let Some(span) = move_only {
            tree.edit(&span);
            tree
        } else {
            let mut parse_span = edit;
            if body.is_none() {
                if let Some(section) = preceding_var_section(&tree, edit.start_byte) {
                    parse_span.start_byte = section.start_byte();
                    parse_span.start_position = section.start_position();
                }
            }
            tree.edit(&parse_span);
            Self::editor_tree(text, symbols, Some(&tree))
        };
        let scope = if body.is_some()
            && body == enclosing_body(&tree, text, edit.start_byte, edit.new_end_byte)
        {
            EditScope::Body
        } else {
            EditScope::Declarations
        };
        (tree, scope, edit)
    }

    /// Parse with `symbols` defined, such as the `preprocessorSymbols` of the
    /// project's `app.json`, so `#if` blocks on them are active.
    pub fn parse_with_symbols<S: AsRef<str>>(&mut self, text: &str, symbols: &[S]) -> ParseResult {
        tree_sitter_al::with_preprocessor_symbols(symbols, || self.parse(text))
    }

    /// Incremental form of [`Self::parse_with_symbols`]. `old_tree` must have
    /// been parsed with the same symbols, because the scanner state stored in
    /// the tree does not record them.
    pub fn parse_incremental_with_symbols<S: AsRef<str>>(
        &mut self,
        text: &str,
        old_tree: &Tree,
        symbols: &[S],
    ) -> ParseResult {
        tree_sitter_al::with_preprocessor_symbols(symbols, || {
            self.parse_incremental(text, old_tree)
        })
    }

    /// Extract syntax errors from an already-parsed tree.
    ///
    /// Used to obtain errors from a cached tree without re-parsing the source.
    /// `source` is the text the tree was parsed from, the alc code mapping reads
    /// keyword text from it.
    pub fn errors_from_tree(tree: &Tree, source: &[u8]) -> Vec<SyntaxError> {
        collect_errors(tree, source)
    }

    /// Parse using a thread-local parser, avoiding repeated `Parser::new()` + `set_language()`.
    ///
    /// Preferred over `AlParser::new()` + `parse()` in hot paths where the parser
    /// is used once and discarded.
    pub fn parse_quick(text: &str) -> ParseResult {
        PARSER.with_borrow_mut(|parser| parser.parse(text))
    }

    /// [`Self::parse_quick`] with `symbols` defined, see
    /// [`Self::parse_with_symbols`].
    pub fn parse_quick_with_symbols<S: AsRef<str>>(text: &str, symbols: &[S]) -> ParseResult {
        tree_sitter_al::with_preprocessor_symbols(symbols, || Self::parse_quick(text))
    }
}

// Tree-sitter's incremental parser can still walk much of a large codeunit.
// When a clean leaf keeps exactly the same token kind, Tree::edit alone can
// move the rest of the tree. Edits touching syntax go through the parser.
fn token_preserving_edit(tree: &Tree, old: &str, new: &str, edit: &InputEdit) -> Option<InputEdit> {
    use crate::binding::ancestors;

    fn word_byte(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_'
    }

    fn plain_identifier(word: &str) -> bool {
        // The scanner can also emit metadata and property keywords, which
        // are legal names in some contexts and absent from is_keyword.
        let kw = crate::language_data::keywords();
        !word.is_empty()
            && !word.as_bytes()[0].is_ascii_digit()
            && word.bytes().all(word_byte)
            && !crate::language_data::is_keyword(word)
            && !kw
                .metadata
                .iter()
                .chain(&kw.property)
                .any(|k| k.keyword.eq_ignore_ascii_case(word))
    }

    let root = tree.root_node();
    // A zero-width insertion can be on either edge of a name. Ask for
    // a byte inside the old token so punctuation does not win the lookup.
    let (mut start, mut stop) = (edit.start_byte, edit.old_end_byte);
    if start == stop {
        if start > 0 && word_byte(old.as_bytes()[start - 1]) {
            start -= 1;
        } else {
            stop += 1;
        }
    }
    let leaf = root.descendant_for_byte_range(start, stop)?;
    if leaf.child_count() != 0
        || leaf.kind() != leaf.grammar_name()
        || leaf.start_byte() > edit.start_byte
        || leaf.end_byte() < edit.old_end_byte
    {
        return None;
    }
    if root.has_error() {
        // Keep parser recovery for damaged members. A separate, intact
        // procedure body can still use the same leaf checks as a clean file.
        let procedure = ancestors(leaf)
            .skip_while(|node| node.kind() != "begin_end_block")
            .find(|node| matches!(node.kind(), "procedure_declaration" | "trigger_declaration"))?;
        if procedure.has_error()
            || procedure.parent()?.kind() != "object_body"
            || ancestors(procedure).any(|node| node.is_error())
        {
            return None;
        }
    }
    let end = edit.new_end_byte + (leaf.end_byte() - edit.old_end_byte);
    let before = old.get(leaf.byte_range())?;
    let after = new.get(leaf.start_byte()..end)?;
    match leaf.kind() {
        "identifier" => {
            let boundary = |b: &u8| b.is_ascii() && !word_byte(*b);
            if !plain_identifier(before)
                || !plain_identifier(after)
                || !old.as_bytes()[..leaf.start_byte()]
                    .last()
                    .is_none_or(boundary)
                || !new.as_bytes().get(end).is_none_or(boundary)
            {
                return None;
            }
        }
        "quoted_identifier" | "string" => {
            let quote = if leaf.kind() == "string" { '\'' } else { '"' };
            let simple = |s: &str| {
                s.strip_prefix(quote)
                    .and_then(|s| s.strip_suffix(quote))
                    .is_some_and(|s| !s.contains([quote, '\r', '\n', '\0']))
            };
            if !simple(before) || !simple(after) {
                return None;
            }
        }
        _ => return None,
    }

    // Inserting at the end of a leaf normally edits the next token's
    // padding. Replace the whole leaf so both boundaries move correctly.
    let pos = leaf.start_position();
    Some(InputEdit {
        start_byte: leaf.start_byte(),
        old_end_byte: leaf.end_byte(),
        new_end_byte: end,
        start_position: pos,
        old_end_position: leaf.end_position(),
        new_end_position: Point::new(pos.row, pos.column + after.len()),
    })
}

// A declaration revealed after a run of comments can extend a previously
// complete (even empty) global var section. Tree-sitter can reuse that
// section and parse the new declaration as a separate object member. Include
// the section in the reparse without moving the diagnostic edit boundary.
fn preceding_var_section(tree: &Tree, start: usize) -> Option<tree_sitter::Node<'_>> {
    let node = tree.root_node().descendant_for_byte_range(start, start)?;
    let body = std::iter::once(node)
        .chain(crate::binding::ancestors(node))
        .find(|n| n.kind() == "object_body")?;
    let member = body.first_child_for_byte(start)?;
    if member.start_byte() < start && !member.is_extra() && !member.is_error() {
        return None;
    }
    std::iter::successors(member.prev_named_sibling(), |n| n.prev_named_sibling())
        .find(|n| !n.is_extra())
        .filter(|n| matches!(n.kind(), "empty_var_section" | "object_var_section"))
}

// A blank line or indentation change between two tokens leaves the parse
// intact. Replace the whole existing gap, since Tree::edit may otherwise
// extend the preceding token on a zero-width insertion at its end.
fn padding_edit(tree: &Tree, old: &str, new: &str, edit: &InputEdit) -> Option<InputEdit> {
    let root = tree.root_node();
    if root.has_error()
        || !old[edit.start_byte..edit.old_end_byte]
            .trim_ascii()
            .is_empty()
        || !new[edit.start_byte..edit.new_end_byte]
            .trim_ascii()
            .is_empty()
    {
        return None;
    }
    let start = old[..edit.start_byte].trim_ascii_end().len();
    let suffix = old[edit.old_end_byte..].trim_ascii_start().len();
    let old_end = old.len() - suffix;
    let new_end = new.len() - suffix;
    // Adding or removing the last separator can split or join tokens.
    if start == old_end || start == new_end {
        return None;
    }
    let left = root.descendant_for_byte_range(start.checked_sub(1)?, start)?;
    let right = root.descendant_for_byte_range(old_end, old_end + 1)?;
    // Whitespace inside a literal, a comment or a directive can be significant.
    if left.end_byte() != start
        || right.start_byte() != old_end
        || [left, right].iter().any(|node| {
            node.child_count() != 0
                || node.is_extra()
                || crate::binding::ancestors(*node).any(|n| n.is_extra())
        })
    {
        return None;
    }
    Some(InputEdit {
        start_byte: start,
        old_end_byte: old_end,
        new_end_byte: new_end,
        start_position: left.end_position(),
        old_end_position: right.start_position(),
        new_end_position: advance(left.end_position(), &new[start..new_end]),
    })
}

/// Match the two unchanged boundaries, measured from opposite ends of
/// the file. Inserting an end and a new procedure inside a body, or
/// commenting out the original end, must recheck other files.
fn enclosing_body(tree: &Tree, source: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    let node = tree.root_node().descendant_for_byte_range(start, end)?;
    let block = std::iter::once(node)
        .chain(crate::binding::ancestors(node))
        .find(|node| {
            node.kind() == "begin_end_block"
                && node.parent().is_some_and(|parent| {
                    matches!(
                        parent.kind(),
                        "procedure_declaration"
                            | "trigger_declaration"
                            | "event_procedure_declaration"
                    )
                })
        })?;
    let begin = block.child(0)?;
    let finish = block.child(block.child_count().checked_sub(1)?)?;
    if begin.kind() != "kw_begin"
        || finish.kind() != "kw_end"
        || begin.is_missing()
        || finish.is_missing()
        || start < begin.end_byte()
        || end > finish.start_byte()
    {
        return None;
    }
    // A directive in a body can change declarations further down the file.
    let line = source[..start].rfind('\n').map_or(0, |offset| offset + 1);
    if source[line..end].contains('#') {
        return None;
    }
    Some((begin.end_byte(), source.len() - finish.start_byte()))
}

fn advance(start: Point, text: &str) -> Point {
    match text.rsplit_once('\n') {
        Some((_, tail)) => Point::new(start.row + text.matches('\n').count(), tail.len()),
        None => Point::new(start.row, start.column + text.len()),
    }
}

/// Cover a batch of UTF-16 editor changes, or a restored unsaved tab, with
/// one byte edit between the old and final normalized sources. This also
/// moves compiler findings when there is no previous editor tree.
pub fn changed_span(old: &str, new: &str) -> InputEdit {
    let prefix = old
        .bytes()
        .zip(new.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let start_byte = old.floor_char_boundary(prefix);
    let suffix = old[start_byte..]
        .bytes()
        .rev()
        .zip(new[start_byte..].bytes().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let old_end_byte = old.ceil_char_boundary(old.len() - suffix);
    let new_end_byte = new.len() - (old.len() - old_end_byte);
    let start_position = advance(Point::new(0, 0), &old[..start_byte]);
    InputEdit {
        start_byte,
        old_end_byte,
        new_end_byte,
        start_position,
        old_end_position: advance(start_position, &old[start_byte..old_end_byte]),
        new_end_position: advance(start_position, &new[start_byte..new_end_byte]),
    }
}

impl Default for AlParser {
    fn default() -> Self {
        Self::new()
    }
}

fn collect_errors(tree: &Tree, source: &[u8]) -> Vec<SyntaxError> {
    let mut errors = Vec::new();
    let tokens = Tokens::new(tree.root_node());
    collect_top_level_recovery_errors(tree.root_node(), source, &mut errors);
    // A cursor walk in pre-order. `walk_tree` hides the tree lifetime from its
    // visitor, which the shared `tokens` needs.
    let mut cursor = tree.walk();
    'walk: loop {
        let node = cursor.node();
        if node.kind() == "legacy_local_incomplete_procedure_pair" {
            let range = node
                .children(&mut node.walk())
                .find(|child| child.kind() == "procedure_declaration")
                .map(|successor| successor.child(0).unwrap_or(successor).range())
                .unwrap_or_else(|| node.range());
            errors.push(alc_error(
                ALC_EXPECTED_TOKEN_CODE,
                "Syntax error, 'end' expected".to_string(),
                range,
            ));
        } else if node.is_error() || node.is_missing() {
            if let Some(mapped) = alc_errors(node, source, &tokens) {
                errors.extend(mapped);
            } else {
                errors.push(SyntaxError {
                    message: if node.is_missing() {
                        format!("Missing {}", node.kind())
                    } else {
                        "Syntax error".to_string()
                    },
                    range: node.range(),
                    code: None,
                });
            }
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'walk;
            }
        }
    }
    errors
}

/// Top-level `_atom` recovery children of `source_file` are not `ERROR` nodes
/// so highlighting stays stable while editing, but anything outside an object,
/// namespace/using declaration, comment or directive is still a syntax error.
/// Adjacent stray tokens on the same line merge into one diagnostic range.
fn collect_top_level_recovery_errors(
    root: tree_sitter::Node<'_>,
    source: &[u8],
    errors: &mut Vec<SyntaxError>,
) {
    if root.kind() != "source_file" {
        return;
    }
    let mut cursor = root.walk();
    let mut pending: Option<tree_sitter::Range> = None;
    for child in root.children(&mut cursor) {
        // Microsoft's source packages can insert a #if line before the
        // original BOM. AL treats it as whitespace, but the grammar can
        // return a standalone identifier before a comment. Leave the bytes
        // in place for incremental parsing and UTF-16 column conversion.
        if child.kind() == "identifier"
            && source.get(child.byte_range()) == Some("\u{feff}".as_bytes())
        {
            continue;
        }
        let valid_top_level = child.is_extra()
            || child.is_error()
            || child.is_missing()
            || matches!(
                child.kind(),
                "namespace_or_using_declaration"
                    | "object_declaration"
                    | "directive"
                    | "comment"
                    | "doc_comment"
                    | "inactive_code"
            );
        if valid_top_level {
            if let Some(range) = pending.take() {
                errors.push(SyntaxError {
                    message: "Unexpected text at top level".to_string(),
                    range,
                    code: None,
                });
            }
            continue;
        }
        let range = child.range();
        if let Some(prev) = &mut pending {
            if prev.end_point.row == range.start_point.row {
                prev.end_byte = range.end_byte;
                prev.end_point = range.end_point;
                continue;
            }
            let finished = *prev;
            *prev = range;
            errors.push(SyntaxError {
                message: "Unexpected text at top level".to_string(),
                range: finished,
                code: None,
            });
        } else {
            pending = Some(range);
        }
    }
    if let Some(range) = pending {
        errors.push(SyntaxError {
            message: "Unexpected text at top level".to_string(),
            range,
            code: None,
        });
    }
}

fn alc_error(code: &'static str, message: String, range: tree_sitter::Range) -> SyntaxError {
    SyntaxError {
        message,
        range,
        code: Some(code),
    }
}

/// The alc errors for one tree-sitter error node, when its shape is one alc
/// was recorded on (tests/alc_syntax_codes.rs). `None` keeps the generic error.
fn alc_errors<'tree>(
    node: tree_sitter::Node<'tree>,
    source: &[u8],
    tokens: &Tokens<'tree>,
) -> Option<Vec<SyntaxError>> {
    if let Some((_, range)) = missing_semicolon_shape(node, tokens) {
        return Some(vec![alc_error(
            ALC_MISSING_SEMICOLON_CODE,
            ALC_MISSING_SEMICOLON_MESSAGE.to_string(),
            range,
        )]);
    }
    // Missing `)`: tree-sitter inserts a zero width MISSING node, alc reports
    // the token that stands where `)` belongs.
    if node.is_missing() && node.kind() == ")" {
        let next = tokens.first_from(node.start_byte())?;
        return Some(vec![alc_error(
            ALC_EXPECTED_TOKEN_CODE,
            "Syntax error, ')' expected".to_string(),
            next.range(),
        )]);
    }
    // Missing `end`: a `procedure` keyword read as an identifier where a
    // statement starts, after a `;`. alc reports 'end' and ';' expected, both on
    // that keyword. The errors tree-sitter raises further on while recovering
    // stay generic.
    if lone_token_error_after(node, &["semicolon"], tokens).is_some()
        && node.child(0)?.kind() == "identifier"
        && node
            .child(0)?
            .utf8_text(source)
            .ok()?
            .eq_ignore_ascii_case("procedure")
    {
        let range = node.range();
        return Some(vec![
            alc_error(
                ALC_EXPECTED_TOKEN_CODE,
                "Syntax error, 'end' expected".to_string(),
                range,
            ),
            alc_error(
                ALC_EXPECTED_TOKEN_CODE,
                "Syntax error, ';' expected".to_string(),
                range,
            ),
        ]);
    }
    None
}

fn root_of(node: tree_sitter::Node) -> tree_sitter::Node {
    let mut root = node;
    while let Some(parent) = root.parent() {
        root = parent;
    }
    root
}

/// The non-empty leaf tokens of a tree outside comments, in source order.
/// Built on the first lookup, so error collection walks the tree once however
/// many errors ask for a neighbouring token.
struct Tokens<'tree> {
    root: tree_sitter::Node<'tree>,
    leaves: std::cell::OnceCell<Vec<tree_sitter::Node<'tree>>>,
}

impl<'tree> Tokens<'tree> {
    fn new(root: tree_sitter::Node<'tree>) -> Self {
        Self {
            root,
            leaves: std::cell::OnceCell::new(),
        }
    }

    fn leaves(&self) -> &[tree_sitter::Node<'tree>] {
        self.leaves.get_or_init(|| {
            let mut leaves = Vec::new();
            let mut cursor = self.root.walk();
            'walk: loop {
                let node = cursor.node();
                let is_comment = node.kind().contains("comment");
                if !is_comment && cursor.goto_first_child() {
                    continue;
                }
                if !is_comment && node.child_count() == 0 && node.start_byte() < node.end_byte() {
                    leaves.push(node);
                }
                while !cursor.goto_next_sibling() {
                    if !cursor.goto_parent() {
                        break 'walk;
                    }
                }
            }
            leaves
        })
    }

    /// The last token that ends at or before `byte`.
    fn last_before(&self, byte: usize) -> Option<tree_sitter::Node<'tree>> {
        let leaves = self.leaves();
        let count = leaves.partition_point(|leaf| leaf.end_byte() <= byte);
        count.checked_sub(1).map(|idx| leaves[idx])
    }

    /// The first token that starts at or after `byte`.
    fn first_from(&self, byte: usize) -> Option<tree_sitter::Node<'tree>> {
        let leaves = self.leaves();
        let idx = leaves.partition_point(|leaf| leaf.start_byte() < byte);
        leaves.get(idx).copied()
    }
}

/// An ERROR node holding exactly one leaf token, inside a `statement_list`
/// and not inside another error. Returns the token before it when its kind is
/// one of `previous_kinds`.
fn lone_token_error_after<'tree>(
    error: tree_sitter::Node<'tree>,
    previous_kinds: &[&str],
    tokens: &Tokens<'tree>,
) -> Option<tree_sitter::Node<'tree>> {
    if !error.is_error() || error.child_count() != 1 || error.child(0)?.child_count() != 0 {
        return None;
    }
    in_statement_list(error)?;
    let previous = tokens.last_before(error.start_byte())?;
    previous_kinds
        .contains(&previous.kind())
        .then_some(previous)
}

/// `Some(())` when `node` sits in a `statement_list` with no error node between.
fn in_statement_list(node: tree_sitter::Node) -> Option<()> {
    let mut ancestor = node.parent();
    while let Some(parent) = ancestor {
        if parent.kind() == "statement_list" {
            return Some(());
        }
        // An error inside another error is part of a recovery cascade (a missing
        // `end`), where alc reports other codes.
        if parent.is_error() {
            return None;
        }
        ancestor = parent.parent();
    }
    None
}

/// Recognise the shape tree-sitter produces for a statement that lacks its
/// `;` and is followed by another statement: an ERROR node holding exactly the
/// first token of the next statement, inside a `statement_list`, directly after
/// a token that can end an expression. alc reports AL0111 on that same token
/// (checked on a statement start, an `exit`, and a second statement on the same
/// line). Returns the byte offset where the `;` belongs, the end of the token
/// before the error. A following `if` is handled by `missing_semicolon_shape`.
pub fn missing_semicolon_insert_byte(error: tree_sitter::Node) -> Option<usize> {
    missing_semicolon_shape(error, &Tokens::new(root_of(error))).map(|(insert, _)| insert)
}

/// Where the `;` belongs and the range alc reports. Besides the single token
/// shape above, a statement that spans several tokens: an ERROR node holding
/// the whole previous statement (a call expression) followed by an `if`
/// statement. alc reports AL0111 on the `if` keyword only, the `;` belongs at
/// the end of the error node.
fn missing_semicolon_shape<'tree>(
    error: tree_sitter::Node<'tree>,
    tokens: &Tokens<'tree>,
) -> Option<(usize, tree_sitter::Range)> {
    if let Some(previous) = lone_token_error_after(
        error,
        &[
            ")",
            "]",
            "identifier",
            "quoted_identifier",
            "integer",
            "decimal",
            "string",
        ],
        tokens,
    ) {
        return Some((previous.end_byte(), error.range()));
    }
    if !error.is_error()
        || error.child_count() != 1
        || error.child(0)?.kind() != "postfix_expression"
    {
        return None;
    }
    in_statement_list(error)?;
    let next = error.next_sibling()?;
    if next.kind() != "statement" {
        return None;
    }
    let keyword = tokens.first_from(next.start_byte())?;
    if keyword.kind() != "kw_if" {
        return None;
    }
    let before = tokens.last_before(error.start_byte())?;
    matches!(before.kind(), "semicolon" | "kw_begin").then(|| (error.end_byte(), keyword.range()))
}

/// Same check for a diagnostic range: find the ERROR node that starts at
/// `error_start_byte` and return where its `;` belongs.
pub fn missing_semicolon_insert_byte_at(tree: &Tree, error_start_byte: usize) -> Option<usize> {
    let tokens = Tokens::new(tree.root_node());
    let mut node = Some(
        tree.root_node()
            .descendant_for_byte_range(error_start_byte, error_start_byte)?,
    );
    while let Some(current) = node {
        // The reported range starts at the error node, or at the `if` of the
        // statement that follows an error node.
        for candidate in [Some(current), current.prev_sibling()]
            .into_iter()
            .flatten()
            .filter(|candidate| candidate.is_error())
        {
            if let Some((insert, range)) = missing_semicolon_shape(candidate, &tokens) {
                if range.start_byte == error_start_byte {
                    return Some(insert);
                }
            }
        }
        node = current.parent();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(tree: &Tree) -> Vec<(u16, tree_sitter::Range, bool)> {
        let mut rows = Vec::new();
        crate::walk_tree(tree.root_node(), &mut |node| {
            rows.push((node.kind_id(), node.range(), node.is_missing()));
        });
        rows
    }

    #[test]
    fn inserting_and_removing_blank_lines_keeps_earlier_local_procedures() {
        let source = "codeunit 50100 Posting\r\n{\r\n    local procedure Earlier() begin exit; end;\r\n    local procedure Work()\r\n    begin\r\n        Message('📦');\r\n        NextStep();\r\n    end;\r\n}";
        let symbols: &[&str] = &[];
        let first_id = |tree: &Tree| {
            let first = source.find("Earlier").unwrap();
            let name = tree
                .root_node()
                .descendant_for_byte_range(first, first + 1)
                .unwrap();
            crate::binding::ancestors(name)
                .find(|n| n.kind() == "procedure_declaration")
                .unwrap()
                .id()
        };
        let initial = AlParser::parse_editor_tree(source, symbols, None);
        let id = first_id(&initial);
        let mut old = source.to_string();
        let mut tree = initial.clone();
        for gap in ["\r\n\r\n        ", "\n\t", " ", "   ", "\r\n        "] {
            let new = source.replace("\r\n        NextStep", &format!("{gap}NextStep"));
            let (edited, scope, _) = AlParser::parse_editor_edit(&new, symbols, &old, tree);
            assert_eq!(scope, EditScope::Body);
            let fresh = AlParser::parse_editor_tree(&new, symbols, None);
            assert_eq!(shape(&edited), shape(&fresh), "{gap:?}");
            assert_eq!(first_id(&edited), id, "reparsed Earlier for {gap:?}");
            tree = edited;
            old = new;
        }
    }

    #[test]
    fn padding_must_remain_between_tokens_and_outside_comments_or_directives() {
        for (body, before, after) in [
            ("RunCheck();", "RunCheck", "Run Check"),
            ("if Ready then RunCheck();", "if Ready", "ifReady"),
            ("// One\n    RunCheck();", "One\n    ", "One "),
            ("// One two\n    RunCheck();", "One two", "One\n two"),
            ("RunCheck(); // Note", "; //", ";\n//"),
            ("Message('One two');", "One two", "One\n two"),
            (
                "#if ACTIVE\n    RunCheck();\n#endif",
                "ACTIVE\n    ",
                "ACTIVE ",
            ),
        ] {
            let old = format!("codeunit 50100 X {{ procedure Work() begin\n{body}\nend; }}");
            let new = old.replace(before, after);
            let symbols = ["ACTIVE"];
            let tree = AlParser::parse_editor_tree(&old, &symbols, None);
            assert!(!tree.root_node().has_error(), "{body}");
            assert!(
                padding_edit(&tree, &old, &new, &changed_span(&old, &new)).is_none(),
                "{body}"
            );
            let edited = AlParser::parse_editor_tree(&new, &symbols, Some((&old, tree)));
            let fresh = AlParser::parse_editor_tree(&new, &symbols, None);
            assert_eq!(shape(&edited), shape(&fresh), "{new}");
        }
    }

    #[test]
    fn revealing_a_global_after_comments_extends_the_var_section() {
        let symbols: &[&str] = &[];
        for existing in ["", "        First: Boolean;\n"] {
            let old = format!(
                "codeunit 50100 X\n{{\n    var\n{existing}        // Former name\n        // CaptionTxt: Label '📦';\n    procedure Work() begin end;\n}}"
            );
            let initial = AlParser::parse_editor_tree(&old, symbols, None);
            for replacement in ["CaptionTxt", "//\n        CaptionTxt", "/* */ CaptionTxt"] {
                let new = old.replace("// CaptionTxt", replacement);
                let fresh = AlParser::parse_editor_tree(&new, symbols, None);
                let (edited, scope, span) =
                    AlParser::parse_editor_edit(&new, symbols, &old, initial.clone());
                assert_eq!(scope, EditScope::Declarations);
                assert_eq!(span.start_byte, changed_span(&old, &new).start_byte);
                assert_eq!(shape(&edited), shape(&fresh), "{new}");
                let undo = AlParser::parse_editor_tree(&old, symbols, Some((&new, edited)));
                assert_eq!(shape(&undo), shape(&initial), "{old}");
            }
        }
    }

    #[test]
    fn only_edits_within_the_same_executable_block_are_body_only() {
        use EditScope::{Body, Declarations};
        let old = "codeunit 50100 Maths\r\n{\r\n    procedure Amount(): Integer\r\n    begin\r\n        /* 📦 */ exit(43);\r\n    end;\r\n    procedure Other() begin end;\r\n}";
        let symbols: &[&str] = &[];
        let first = AlParser::parse_editor_tree(old, symbols, None);
        assert!(!first.root_node().has_error());
        for (from, to, expected) in [
            ("43", "44", Body),
            ("43)", "", Body),
            ("43", "SomeValue", Body),
            ("📦", "配送", Body),
            ("exit(43);", "begin Message('ok'); end; exit(4);", Body),
            ("exit(43);", "", Body),
            ("Amount", "Charge", Declarations),
            ("Amount()", "Amount(Value: Integer)", Declarations),
            ("Integer", "Decimal", Declarations),
            ("procedure Amount", "local procedure Amount", Declarations),
            ("exit(43);", "end; procedure Added() begin", Declarations),
            (
                "exit(43);",
                "#define TEST\r\n        exit(43);",
                Declarations,
            ),
            ("Other", "Third", Declarations),
        ] {
            let changed = old.replacen(from, to, 1);
            let (next, scope, _) =
                AlParser::parse_editor_edit(&changed, symbols, old, first.clone());
            assert_eq!(
                scope,
                expected,
                "{from:?} -> {to:?}: {}",
                next.root_node().to_sexp()
            );
            let (_, undo, _) = AlParser::parse_editor_edit(old, symbols, &changed, next);
            assert_eq!(undo, expected, "undo {from:?} -> {to:?}");
        }
    }

    #[test]
    fn editor_edits_match_a_fresh_tree_including_byte_positions_and_recovery() {
        let symbols = ["ACTIVE"];
        let mut source = "codeunit 50100 Posting\r\n{\r\n#if ACTIVE\r\n    procedure Work()\r\n    begin\r\n        Message('😀 café');\r\n    end;\r\n#endif\r\n}\r\n".to_string();
        let mut tree = AlParser::parse_editor_tree(&source, &symbols, None);
        for (old, replacement) in [
            ("😀 café", "😃 CAFÉ"),
            ("CAFÉ", "CAFE\r\n// extra"),
            ("CAFE\r\n// extra", "café"),
            ("');", "')"),
            ("')", "');"),
            ("#if ACTIVE", "#if UNKNOWN"),
            ("Work", "Calculate"),
            ("#if UNKNOWN", "#if ACTIVE"),
            ("codeunit", "// preface\ncodeunit"),
            ("// preface\n", ""),
            ("}\r\n", "}"),
            ("}", "}\n// tail"),
        ] {
            assert!(source.contains(old));
            let next = source.replacen(old, replacement, 1);
            let edited = AlParser::parse_editor_tree(&next, &symbols, Some((&source, tree)));
            let fresh = AlParser::parse_quick_with_symbols(&next, &symbols);
            assert_eq!(shape(&edited), shape(&fresh.tree), "{next}");
            let errors = AlParser::errors_from_tree(&edited, next.as_bytes());
            assert!(errors
                .iter()
                .map(|e| (&e.message, e.range, e.code))
                .eq(fresh.errors.iter().map(|e| (&e.message, e.range, e.code))));
            tree = edited;
            source = next;
        }
    }

    #[test]
    fn test_parse_empty_string() {
        let mut parser = AlParser::new();
        let result = parser.parse("");
        assert!(result.tree.root_node().child_count() == 0 || result.errors.is_empty());
    }

    #[test]
    fn test_parse_just_whitespace() {
        let mut parser = AlParser::new();
        let result = parser.parse("   \n\n   ");
        assert!(result.errors.is_empty());
    }

    #[test]
    fn test_parse_unicode_content() {
        let mut parser = AlParser::new();
        let result = parser.parse("codeunit 50100 \"Ünîcödé Tëst\" { }");
        assert!(result.tree.root_node().child_count() > 0);
    }

    #[test]
    fn test_parse_very_long_line() {
        let mut parser = AlParser::new();
        let long_name = "A".repeat(1000);
        let source = format!("codeunit 50100 \"{}\" {{ }}", long_name);
        let result = parser.parse(&source);
        assert!(result.tree.root_node().child_count() > 0);
    }

    #[test]
    fn test_parse_deeply_nested() {
        let mut parser = AlParser::new();
        let source = r#"codeunit 50100 Test {
    procedure Deep()
    begin
        if true then begin
            if true then begin
                if true then begin
                    if true then begin
                        if true then begin
                            Message('deep');
                        end;
                    end;
                end;
            end;
        end;
    end;
}"#;
        let result = parser.parse(source);
        // Should parse without stack overflow
        assert!(result.tree.root_node().child_count() > 0);
    }

    #[test]
    fn test_parse_incremental_after_edit() {
        let mut parser = AlParser::new();
        let source1 = "codeunit 50100 Test { }";
        let result1 = parser.parse(source1);
        let source2 = "codeunit 50100 Test { procedure A() begin end; }";
        let result2 = parser.parse_incremental(source2, &result1.tree);
        assert!(result2.tree.root_node().child_count() > 0);
    }

    #[test]
    fn test_parser_default_trait() {
        let mut parser = AlParser::default();
        let result = parser.parse("codeunit 50100 Test { }");
        assert!(result.tree.root_node().child_count() > 0);
    }

    #[test]
    fn test_syntax_error_on_invalid_code() {
        let mut parser = AlParser::new();
        let result = parser.parse("codeunit 50100 Test { procedure () begin end; }");
        // Invalid code with missing procedure name may produce errors
        // At minimum it should not panic
        let _ = result;
    }

    #[test]
    fn test_errors_from_tree_extracts_without_reparse() {
        // `errors_from_tree` should yield the same errors as the original parse,
        // operating on a cached tree without re-parsing the source.
        let mut parser = AlParser::new();
        let source = "codeunit 50100 Test { procedure () begin end; }";
        let result = parser.parse(source);

        let from_tree = AlParser::errors_from_tree(&result.tree, source.as_bytes());

        assert_eq!(
            from_tree.len(),
            result.errors.len(),
            "errors_from_tree should match the parse result's error count"
        );
        for (a, b) in from_tree.iter().zip(result.errors.iter()) {
            assert_eq!(a.message, b.message);
            assert_eq!(a.range.start_byte, b.range.start_byte);
            assert_eq!(a.range.end_byte, b.range.end_byte);
        }
    }

    #[test]
    fn test_errors_from_tree_empty_for_valid_code() {
        let mut parser = AlParser::new();
        let source = "codeunit 50100 Test { }";
        let result = parser.parse(source);
        let from_tree = AlParser::errors_from_tree(&result.tree, source.as_bytes());
        assert!(
            from_tree.is_empty(),
            "valid code should yield no errors from the cached tree"
        );
    }

    // List of [Interface IFoo] syntax

    #[test]
    fn test_parse_list_of_interface_variable() {
        let mut parser = AlParser::new();
        let source = r#"codeunit 50100 "Test"
{
    var
        Tools: List of [Interface "AOAI Function"];

    procedure DoSomething()
    var
        LocalList: List of [Interface IMyInterface];
    begin
    end;
}"#;
        let result = parser.parse(source);
        assert!(
            result.tree.root_node().child_count() > 0,
            "Should parse List of [Interface ...] successfully"
        );
        let root_text = result.tree.root_node().to_sexp();
        assert!(
            !root_text.contains("ERROR"),
            "No parse errors expected for List of [Interface ...] syntax"
        );
    }

    #[test]
    fn test_parse_list_of_interface_return_type() {
        let mut parser = AlParser::new();
        let source = r#"codeunit 50100 "Test"
{
    procedure GetTools(): List of [Interface "AOAI Function"]
    var
        List: List of [Interface "AOAI Function"];
    begin
        exit(List);
    end;
}"#;
        let result = parser.parse(source);
        assert!(result.tree.root_node().child_count() > 0);
        let root_text = result.tree.root_node().to_sexp();
        assert!(
            !root_text.contains("ERROR"),
            "No parse errors expected for List of [Interface ...] return type"
        );
    }

    #[test]
    fn test_deeply_nested_does_not_stackoverflow() {
        let mut parser = AlParser::new();
        let mut code = String::from("codeunit 1 Test { trigger OnRun() { ");
        for _ in 0..500 {
            code.push_str("if true then begin ");
        }
        for _ in 0..500 {
            code.push_str("end; ");
        }
        code.push_str("} }");
        let result = parser.parse(&code);
        let _ = result;
    }

    fn many_errors_source(line: &str, lines: usize) -> String {
        let mut source = String::from("codeunit 50100 C\n{\n    procedure P()\n    begin\n");
        for _ in 0..lines {
            source.push_str("        ");
            source.push_str(line);
            source.push('\n');
        }
        source.push_str("    end;\n}\n");
        source
    }

    /// Error collection on N errors stays close to linear. Each statement here
    /// lacks its `;`, which takes the path that looks up the previous token.
    #[test]
    fn many_errors_parse_in_bounded_time() {
        for line in ["x := ;", "x := 1"] {
            let source = many_errors_source(line, 5_000);
            let tree = AlParser::parse_quick(&source).tree;
            let started = std::time::Instant::now();
            let errors = AlParser::errors_from_tree(&tree, source.as_bytes());
            let elapsed = started.elapsed();
            eprintln!(
                "many_errors {line:?}: {} errors in {elapsed:?}",
                errors.len()
            );
            assert!(errors.len() >= 4_000, "{line:?}: {} errors", errors.len());
            assert!(
                elapsed < std::time::Duration::from_secs(2),
                "{line:?} took {elapsed:?}"
            );
        }
    }

    #[test]
    fn preprocessor_symbols_activate_if_block() {
        let source =
            "codeunit 50100 C\n{\n#if CLEAN24\n    procedure NewApi() begin end;\n#endif\n}\n";
        let names = |result: ParseResult| -> Vec<String> {
            fn walk(symbols: &[crate::SyntaxDocumentSymbol], out: &mut Vec<String>) {
                for symbol in symbols {
                    out.push(symbol.name.clone());
                    walk(symbol.children.as_deref().unwrap_or_default(), out);
                }
            }
            let mut out = Vec::new();
            walk(
                &crate::symbols::extract_document_symbols(&result.tree, source),
                &mut out,
            );
            out
        };
        let has_new_api = |names: Vec<String>| names.iter().any(|name| name == "NewApi");

        assert!(has_new_api(names(AlParser::parse_quick_with_symbols(
            source,
            &["CLEAN24"]
        ))));
        assert!(
            has_new_api(names(AlParser::parse_quick_with_symbols(
                source,
                &["clean24"]
            ))),
            "a second parse with the symbols still sees the block"
        );
        assert!(
            !has_new_api(names(AlParser::parse_quick(source))),
            "a plain parse on the same thread does not inherit the symbols"
        );
        assert!(!has_new_api(names(
            AlParser::new().parse_with_symbols(source, &["CLEAN25"])
        )));
    }

    /// `#if` levels past the scanner's 64 tracked frames are
    /// counted. Their `#else` and `#endif` leave the tracked frames alone, so
    /// level 64 stays inactive and the levels around it keep their state. The
    /// source nests 66 levels: 63 active, an inactive 64th, two past the limit.
    #[test]
    fn if_nesting_past_64_levels_keeps_the_tracked_frames() {
        let mut source =
            String::from("#define ACTIVE\ncodeunit 50100 T\n{\n    procedure P()\n    begin\n");
        source.push_str(&"#if ACTIVE\n".repeat(63));
        source.push_str(
            "#if MISSING\n#if OTHER\n#if DEEP\n        Deep();\n#endif\n        InOverflow();\n\
             #else\n        InOverflowElse();\n#endif\n        Hidden();\n#endif\n        Shown63();\n",
        );
        source.push_str(&"#endif\n".repeat(63));
        source.push_str("        Shown();\n    end;\n}\n");

        let result = AlParser::new().parse(&source);
        let mut calls = Vec::new();
        let mut stack = vec![result.tree.root_node()];
        while let Some(node) = stack.pop() {
            if node.kind() == "statement" {
                calls.push(node.utf8_text(source.as_bytes()).unwrap().to_string());
                continue;
            }
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
        }
        calls.sort();
        assert_eq!(calls, ["Shown()", "Shown63()"]);
    }

    #[test]
    fn legacy_local_incomplete_procedure_pair_reports_missing_end_and_keeps_both_symbols() {
        let source = r#"codeunit 50100 T
{
    local procedure Incomplete()
    begin
        A();

    procedure Successor()
    begin
        B();
    end;
}"#;
        let result = AlParser::parse_quick(source);
        assert!(
            result
                .tree
                .root_node()
                .to_sexp()
                .contains("legacy_local_incomplete_procedure_pair"),
            "fixture must exercise the recovery node: {}",
            result.tree.root_node().to_sexp()
        );
        assert!(
            result.errors.iter().any(|err| {
                err.code == Some(ALC_EXPECTED_TOKEN_CODE)
                    && err.message.contains("'end' expected")
                    && err.range.start_point.row == 6
            }),
            "expected missing 'end' error at successor procedure line, got: {:?}",
            result.errors
        );

        let symbols = crate::symbols::extract_document_symbols(&result.tree, source);
        let obj = symbols.first().expect("codeunit symbol");
        let child_names: Vec<&str> = obj
            .children
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(child_names, vec!["Incomplete", "Successor"]);
        let children = obj.children.as_deref().unwrap();
        assert!(
            children[0].range.end.line < children[1].range.start.line,
            "incomplete procedure range must end before successor: {:?} vs {:?}",
            children[0].range,
            children[1].range
        );
    }

    #[test]
    fn preprocessor_wrapped_bom_is_trivia_and_keeps_the_next_error_at_its_column() {
        let text =
            "#if not CLEAN29\r\n\u{feff}// Header\r\ncodeunit 50200 Sample { }\r\n#endif\r\n";
        let parsed = AlParser::parse_quick(text);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let changed = text.replace("// Header", " Bogus");
        let tree = AlParser::parse_editor_tree(&changed, &[] as &[&str], Some((text, parsed.tree)));
        let errors = AlParser::errors_from_tree(&tree, changed.as_bytes());
        assert_eq!(errors.len(), 1);
        assert_eq!(
            &changed[errors[0].range.start_byte..errors[0].range.end_byte],
            "Bogus"
        );
        let span = crate::ts_range_to_syntax(&errors[0].range, changed.as_bytes());
        assert_eq!((span.start.line, span.start.character), (1, 2));
        assert_eq!(span.end.character, 7);
    }

    #[test]
    fn stray_top_level_tokens_report_error_while_object_stays_navigable() {
        let source = r#"StrayText
codeunit 50100 ValidUnit
{
    procedure Run()
    begin
    end;
}
TrailingGarbage 123
"#;
        let result = AlParser::parse_quick(source);
        let top_errors: Vec<_> = result
            .errors
            .iter()
            .filter(|e| e.message == "Unexpected text at top level")
            .collect();
        assert_eq!(
            top_errors.len(),
            2,
            "expected one error before and one after the object, got: {:?}",
            result.errors
        );
        assert_eq!(top_errors[0].range.start_point.row, 0);
        assert_eq!(top_errors[1].range.start_point.row, 7);

        let symbols = crate::symbols::extract_document_symbols(&result.tree, source);
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "ValidUnit");
        let procs: Vec<&str> = symbols[0]
            .children
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(procs, vec!["Run"]);
    }
}
