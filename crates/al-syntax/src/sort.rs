//! AL object member sorting.
//!
//! Sorts the members of each AL object in a file into a canonical order:
//!   1. properties and sections, in source order
//!   2. `var` and `protected var` sections, in source order
//!   3. triggers, events and procedures, each group alphabetically
//!
//! Members, their attributes and the directives between them come from the
//! syntax tree. Whole lines move, each with its own line ending, so the sorted
//! text holds exactly the input's lines. A member takes the comments attached
//! to it along.
//!
//! A directive in an object body (`#if`, `#pragma`, `#region`) applies to the
//! members around it, so it is a fixed point: the members between two of them
//! are sorted on their own and none crosses one.
//!
//! [`sort_members`] parses its own result and compares the members with those
//! of the input. Every caller gets either text that passed that check or the
//! reason why there is none.

use std::ops::Range;

use tree_sitter::{Node, Tree};

use crate::parser::{AlParser, ParseResult, SyntaxError};
use crate::IdentifierText;

/// Why [`sort_members`] left a file alone. `Display` gives the text for the
/// user. Lines count from 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SortRefusal {
    /// The source has syntax errors, described in the text.
    SyntaxErrors(String),
    /// The source has code and none of it is an AL object.
    NoObject,
    /// A member that has to move shares this line with other code.
    SharedLine(usize),
    /// The code on this line is not a member that can be moved.
    UnknownMember(usize),
    /// The sorted text did not pass the comparison with the source.
    Unverified(String),
}

impl std::fmt::Display for SortRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SyntaxErrors(details) => write!(f, "AL syntax errors: {details}"),
            Self::NoObject => write!(f, "no complete AL object was found"),
            Self::SharedLine(line) => write!(
                f,
                "line {line} holds a member together with other code, put the member on its own lines"
            ),
            Self::UnknownMember(line) => {
                write!(f, "the code at line {line} is not a member that can be moved")
            }
            Self::Unverified(what) => write!(f, "the sorted text was discarded: {what}"),
        }
    }
}

impl std::error::Error for SortRefusal {}

impl SortRefusal {
    fn detail(&self) -> String {
        match self {
            Self::Unverified(what) => what.clone(),
            other => other.to_string(),
        }
    }
}

/// Sort AL object members in canonical order.
///
/// `symbols` are the preprocessor symbols of the file's project. Every object
/// in the file is sorted on its own. The result equals the input when there is
/// nothing to move.
pub fn sort_members<S: AsRef<str>>(text: &str, symbols: &[S]) -> Result<String, SortRefusal> {
    let parsed = AlParser::parse_quick_with_symbols(text, symbols);
    let Some(sorted) = reorder(text, &parsed)? else {
        return Ok(text.to_string());
    };
    verify(text, &parsed, &sorted, symbols)?;
    Ok(sorted)
}

/// The text with its members in order, or `None` when they already are.
fn reorder(text: &str, parsed: &ParseResult) -> Result<Option<String>, SortRefusal> {
    if parsed.tree.root_node().has_error() || !parsed.errors.is_empty() {
        return Err(SortRefusal::SyntaxErrors(describe_errors(&parsed.errors)));
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut order: Vec<usize> = (0..lines.len()).collect();
    let mut moved = false;
    for object in objects(&parsed.tree)? {
        let layout = BodyLayout::read(object, text, &lines);
        for run in &layout.runs {
            let sorted = run.sorted_rows();
            let rows = run.rows();
            if sorted.iter().copied().eq(rows.clone()) {
                continue;
            }
            if let Some(refusal) = layout.refusal.clone() {
                return Err(refusal);
            }
            order.splice(rows, sorted);
            moved = true;
        }
    }
    Ok(moved.then(|| order.into_iter().map(|row| lines[row]).collect()))
}

fn describe_errors(errors: &[SyntaxError]) -> String {
    let details: Vec<String> = errors
        .iter()
        .take(3)
        .map(|error| {
            format!(
                "{} at {}:{}",
                error.message,
                error.range.start_point.row + 1,
                error.range.start_point.column + 1
            )
        })
        .collect();
    details.join("; ")
}

/// The object declarations of a file. A file of comments, directives, inactive
/// code and `namespace`/`using` lines has none and nothing to sort.
fn objects(tree: &Tree) -> Result<Vec<Node<'_>>, SortRefusal> {
    let root = tree.root_node();
    let mut cursor = root.walk();
    let (objects, other): (Vec<Node>, Vec<Node>) = root
        .children(&mut cursor)
        .partition(|node| node.kind() == "object_declaration");
    let has_other_code = other.iter().any(|node| {
        !matches!(
            node.kind(),
            "comment" | "directive" | "inactive_code" | "namespace_or_using_declaration"
        )
    });
    if objects.is_empty() && has_other_code {
        return Err(SortRefusal::NoObject);
    }
    Ok(objects)
}

/// Canonical position of a member's group in its object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    /// Object properties and sections such as `fields` and `keys`. alc 18.1
    /// rejects a property after a procedure (AL0104) and a section after one
    /// (AL0926).
    Preamble,
    Var,
    Trigger,
    Event,
    Procedure,
}

/// One direct child of an object body. `rows` are its whole lines.
struct Piece<'a> {
    kind: PieceKind,
    rows: Range<usize>,
    text: &'a str,
}

enum PieceKind {
    Member {
        group: Group,
        name: String,
    },
    Comment {
        doc: bool,
    },
    Fixed,
    /// A line of a branch that this build leaves out.
    Inactive,
    EndIf,
    /// A `;` after a member, or code the sort does not know.
    Stray {
        known: bool,
    },
}

impl<'a> Piece<'a> {
    fn read(node: Node, text: &'a str) -> Self {
        let source = &text[node.byte_range()];
        let start = node.start_position().row;
        let end = node.end_position();
        // Inactive code and doc comments can end at column 0 of the next line.
        let last = if end.column == 0 && end.row > start {
            end.row - 1
        } else {
            end.row
        };
        let kind = match node.kind() {
            "comment" => PieceKind::Comment {
                doc: source.starts_with("///") && !source.starts_with("////"),
            },
            "directive" if directive_word(source) == "endif" => PieceKind::EndIf,
            "directive" => PieceKind::Fixed,
            "inactive_code" => PieceKind::Inactive,
            _ if !directives_are_balanced(node, text) => PieceKind::Fixed,
            kind => match group_of(kind) {
                Some(group) => PieceKind::Member {
                    group,
                    name: member_name(node, text),
                },
                None => PieceKind::Stray {
                    known: kind == "semicolon",
                },
            },
        };
        Self {
            kind,
            rows: start..last + 1,
            text: source,
        }
    }
}

fn group_of(kind: &str) -> Option<Group> {
    Some(match kind {
        "property_assignment"
        | "object_section"
        | "key_section"
        | "key_declaration"
        | "enum_value_declaration" => Group::Preamble,
        "object_var_section" | "empty_var_section" => Group::Var,
        "trigger_declaration" => Group::Trigger,
        "event_declaration" => Group::Event,
        "procedure_declaration" => Group::Procedure,
        _ => return None,
    })
}

/// The sort key inside a group. Properties, sections and `var` sections have
/// none, which keeps their source order.
fn member_name(node: Node, text: &str) -> String {
    if !matches!(
        node.kind(),
        "trigger_declaration" | "event_declaration" | "procedure_declaration"
    ) {
        return String::new();
    }
    let mut cursor = node.walk();
    let name = node.child_by_field_name("name").or_else(|| {
        node.children(&mut cursor)
            .find_map(|child| child.child_by_field_name("name"))
    });
    name.map(|name| text[name.byte_range()].unquote_identifier().to_lowercase())
        .unwrap_or_default()
}

/// The lower-case keyword of a directive line and what follows it.
fn directive_parts(directive: &str) -> (String, &str) {
    let rest = directive.trim().trim_start_matches('#').trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(rest.len());
    (rest[..end].to_ascii_lowercase(), &rest[end..])
}

fn directive_word(directive: &str) -> String {
    directive_parts(directive).0
}

/// Whether every block that a directive inside `member` opens also closes
/// there. A member holding one half of an `#if`, `#region` or `#pragma
/// warning` pair has to stay next to the other half.
fn directives_are_balanced(member: Node, text: &str) -> bool {
    let (mut ifs, mut regions, mut pragmas) = (0i32, 0i32, 0i32);
    let mut balanced = true;
    crate::walk_tree_until(member, &mut |node| {
        if node.kind() == "directive" {
            let (word, rest) = directive_parts(&text[node.byte_range()]);
            match word.as_str() {
                "if" => ifs += 1,
                "endif" => ifs -= 1,
                "else" | "elif" => balanced &= ifs > 0,
                "region" => regions += 1,
                "endregion" => regions -= 1,
                "pragma" => {
                    let rest = rest.to_ascii_lowercase();
                    let mut words = rest.split_whitespace().skip(1);
                    match words.next() {
                        Some("disable") => pragmas += 1,
                        Some("restore" | "enable") => pragmas -= 1,
                        _ => {}
                    }
                }
                _ => balanced = false,
            }
            balanced &= ifs >= 0 && regions >= 0 && pragmas >= 0;
        }
        balanced
    });
    balanced && ifs == 0 && regions == 0 && pragmas == 0
}

/// A member with the comments that move with it.
struct Unit {
    rows: Range<usize>,
    group: Group,
    name: String,
}

/// Members between two fixed points. Only blank lines separate them.
struct Run {
    units: Vec<Unit>,
}

impl Run {
    fn rows(&self) -> Range<usize> {
        match (self.units.first(), self.units.last()) {
            (Some(first), Some(last)) => first.rows.start..last.rows.end,
            _ => 0..0,
        }
    }

    /// The rows of the run in canonical order. The blank lines between two
    /// members stay where they are: the first gap stays the first gap.
    fn sorted_rows(&self) -> Vec<usize> {
        let mut sorted: Vec<&Unit> = self.units.iter().collect();
        sorted.sort_by(|a, b| (a.group, &a.name).cmp(&(b.group, &b.name)));
        let mut gaps = self
            .units
            .windows(2)
            .map(|pair| pair[0].rows.end..pair[1].rows.start);
        sorted
            .into_iter()
            .flat_map(|unit| unit.rows.clone().chain(gaps.next().unwrap_or(0..0)))
            .collect()
    }
}

/// The members of one object body, split at its fixed points.
struct BodyLayout<'a> {
    pieces: Vec<Piece<'a>>,
    runs: Vec<Run>,
    /// Why the members must stay where they are. It only matters when one of
    /// them would move.
    refusal: Option<SortRefusal>,
}

impl<'a> BodyLayout<'a> {
    fn read(object: Node, text: &'a str, lines: &[&str]) -> Self {
        let mut layout = Self {
            pieces: Vec::new(),
            runs: Vec::new(),
            refusal: None,
        };
        let Some(body) = object.child_by_field_name("body") else {
            return layout;
        };
        let mut cursor = body.walk();
        layout.pieces = body
            .named_children(&mut cursor)
            .map(|node| Piece::read(node, text))
            .collect();

        let open = body.start_position().row;
        let close = body.end_position().row;
        let mut builder = RunBuilder {
            lines,
            fixed_end: open + 1,
            after_endif: false,
            units: Vec::new(),
            comments: Vec::new(),
            runs: Vec::new(),
            refusal: None,
        };
        for piece in &layout.pieces {
            builder.add(piece);
        }
        builder.end_run(close);
        layout.runs = builder.runs;
        layout.refusal = builder.refusal;
        layout
    }

    /// The text of the members of each run and of what separates the runs.
    /// The members of a run are in text order, so two layouts are equal when
    /// each member kept its text and its place between the fixed points.
    ///
    /// The members of an inactive branch are compared as members in the build
    /// that compiles it, here as lines, its nested directives included.
    fn contents(&self) -> Vec<Vec<&'a str>> {
        let mut contents = vec![Vec::new()];
        // The `#if` depth inside the inactive branch around the piece.
        let mut inactive: Option<u32> = None;
        for piece in &self.pieces {
            let joins_run = match piece.kind {
                PieceKind::Comment { .. } => continue,
                PieceKind::Member { .. } | PieceKind::Stray { .. } => true,
                PieceKind::Inactive => {
                    inactive.get_or_insert(0);
                    true
                }
                PieceKind::Fixed | PieceKind::EndIf => match &mut inactive {
                    Some(depth) => match directive_word(piece.text).as_str() {
                        "if" => {
                            *depth += 1;
                            true
                        }
                        "endif" if *depth > 0 => {
                            *depth -= 1;
                            true
                        }
                        "else" | "elif" | "endif" => *depth > 0,
                        _ => true,
                    },
                    None => false,
                },
            };
            if joins_run {
                if let Some(run) = contents.last_mut() {
                    run.push(piece.text);
                }
            } else {
                inactive = None;
                contents.push(vec![piece.text]);
                contents.push(Vec::new());
            }
        }
        for run in &mut contents {
            run.sort_unstable();
        }
        contents
    }
}

struct RunBuilder<'l, 't> {
    lines: &'l [&'t str],
    /// The row after the last fixed point.
    fixed_end: usize,
    after_endif: bool,
    units: Vec<Unit>,
    /// Comments since the last member or fixed point.
    comments: Vec<(Range<usize>, bool)>,
    runs: Vec<Run>,
    refusal: Option<SortRefusal>,
}

impl RunBuilder<'_, '_> {
    fn refuse(&mut self, refusal: SortRefusal) {
        self.refusal.get_or_insert(refusal);
    }

    /// The row after the last member, or after the last fixed point when the
    /// run has no member yet.
    fn last_end(&self) -> usize {
        self.units
            .last()
            .map_or(self.fixed_end, |unit| unit.rows.end)
    }

    fn add(&mut self, piece: &Piece) {
        match &piece.kind {
            PieceKind::Comment { doc } => self.comments.push((piece.rows.clone(), *doc)),
            PieceKind::Fixed | PieceKind::Inactive | PieceKind::EndIf => {
                self.end_run(piece.rows.start);
                self.fixed_end = piece.rows.end;
                self.after_endif = matches!(piece.kind, PieceKind::EndIf);
            }
            PieceKind::Stray { known } => {
                if !known {
                    self.refuse(SortRefusal::UnknownMember(piece.rows.start + 1));
                }
                self.give_comments_to_last_unit(self.comments.len());
                match self.units.last_mut() {
                    Some(unit) => unit.rows.end = unit.rows.end.max(piece.rows.end),
                    None => self.refuse(SortRefusal::UnknownMember(piece.rows.start + 1)),
                }
            }
            PieceKind::Member { group, name } => self.add_member(piece, *group, name),
        }
    }

    fn give_comments_to_last_unit(&mut self, count: usize) {
        if let Some(unit) = self.units.last_mut() {
            for (rows, _) in self.comments.drain(..count) {
                unit.rows.end = unit.rows.end.max(rows.end);
            }
        }
    }

    /// Hand the comments directly under the last member to it. `next` is the
    /// row of the code that follows. A comment that also touches that code, or
    /// a doc comment, belongs to the code.
    fn attach_trailing_comments(&mut self, next: Option<usize>) {
        if self.units.is_empty() {
            return;
        }
        let same_line = self
            .comments
            .iter()
            .take_while(|(rows, _)| rows.start < self.last_end())
            .count();
        self.give_comments_to_last_unit(same_line);

        let mut end = self.last_end();
        let mut under = 0;
        for (rows, doc) in &self.comments {
            if rows.start != end || *doc {
                break;
            }
            end = rows.end;
            under += 1;
        }
        let touches_next = self
            .comments
            .get(under)
            .map(|(rows, _)| rows.start)
            .or(next)
            == Some(end);
        if !touches_next {
            self.give_comments_to_last_unit(under);
        }
    }

    fn add_member(&mut self, piece: &Piece, group: Group, name: &str) {
        self.attach_trailing_comments(Some(piece.rows.start));
        // A comment above the first member with a blank line under it is about
        // the object or the directive it follows, and stays there.
        let mut first = 0;
        if self.units.is_empty() {
            first = self.comments.len();
            let mut start = piece.rows.start;
            for (index, (rows, _)) in self.comments.iter().enumerate().rev() {
                if rows.end < start {
                    break;
                }
                start = rows.start;
                first = index;
            }
            if let Some(doc) = self.comments.iter().position(|(_, doc)| *doc) {
                first = first.min(doc);
            }
            if let Some((rows, _)) = first.checked_sub(1).map(|last| &self.comments[last]) {
                self.fixed_end = self.fixed_end.max(rows.end);
                self.after_endif = false;
            }
        }
        let start = self
            .comments
            .get(first)
            .map_or(piece.rows.start, |(rows, _)| {
                rows.start.min(piece.rows.start)
            });
        self.comments.clear();

        if start < self.last_end() {
            if let Some(unit) = self.units.last_mut() {
                if unit.group != Group::Preamble || group != Group::Preamble {
                    self.refuse(SortRefusal::SharedLine(start + 1));
                } else {
                    unit.rows.end = unit.rows.end.max(piece.rows.end);
                    return;
                }
            } else {
                self.refuse(SortRefusal::SharedLine(start + 1));
            }
        }
        // In another build the branch above this `#endif` can hold the
        // attribute or the header line of the member under it.
        if self.units.is_empty() && self.after_endif && start == self.fixed_end {
            self.fixed_end = piece.rows.end;
            self.after_endif = false;
            return;
        }
        self.units.push(Unit {
            rows: start..piece.rows.end,
            group,
            name: name.to_string(),
        });
    }

    /// Close the run in front of the fixed point on `row`.
    fn end_run(&mut self, row: usize) {
        self.attach_trailing_comments(None);
        self.comments.clear();
        if self.last_end() > row {
            self.refuse(SortRefusal::SharedLine(row + 1));
        }
        let units = std::mem::take(&mut self.units);
        for pair in units.windows(2) {
            let mut gap = pair[0].rows.end..pair[1].rows.start;
            if let Some(row) = gap.find(|row| !self.lines[*row].trim().is_empty()) {
                self.refuse(SortRefusal::UnknownMember(row + 1));
            }
        }
        self.runs.push(Run { units });
    }
}

/// Compare the sorted text with its source: it parses, each object holds the
/// same members with the same text between the same fixed points, and sorting
/// it again moves nothing. The comparison runs for the project's symbols, and
/// for a file with `#if` also with none and with all of its symbols defined.
fn verify<S: AsRef<str>>(
    source: &str,
    parsed: &ParseResult,
    sorted: &str,
    symbols: &[S],
) -> Result<(), SortRefusal> {
    let sorted_parse = AlParser::parse_quick_with_symbols(sorted, symbols);
    compare_members(source, parsed, sorted, &sorted_parse)?;
    if reorder(sorted, &sorted_parse)?.is_some() {
        return Err(SortRefusal::Unverified(
            "a second sort would move more members".to_string(),
        ));
    }

    let conditions = condition_symbols(&parsed.tree, source);
    if conditions.is_empty() {
        return Ok(());
    }
    let mut all: Vec<&str> = symbols.iter().map(AsRef::as_ref).collect();
    all.extend(conditions);
    all.sort_unstable();
    all.dedup();
    for symbols in [Vec::new(), all] {
        let parsed = AlParser::parse_quick_with_symbols(source, &symbols);
        // A file can be written for one build only.
        if parsed.errors.is_empty() {
            let sorted_parse = AlParser::parse_quick_with_symbols(sorted, &symbols);
            compare_members(source, &parsed, sorted, &sorted_parse).map_err(|refusal| {
                let build = match symbols.as_slice() {
                    [] => "without preprocessor symbols".to_string(),
                    symbols => format!("with {} defined", symbols.join(", ")),
                };
                SortRefusal::Unverified(format!("in a build {build}, {}", refusal.detail()))
            })?;
        }
    }
    Ok(())
}

/// The symbols that the file's `#if` and `#elif` lines name.
fn condition_symbols<'a>(tree: &Tree, text: &'a str) -> Vec<&'a str> {
    let mut symbols = Vec::new();
    crate::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "directive" {
            return;
        }
        let (word, condition) = directive_parts(&text[node.byte_range()]);
        if matches!(word.as_str(), "if" | "elif") {
            let condition = condition.split("//").next().unwrap_or_default();
            symbols.extend(
                condition
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .filter(|word| {
                        !word.is_empty()
                            && !["and", "or", "not", "true", "false"]
                                .iter()
                                .any(|keyword| word.eq_ignore_ascii_case(keyword))
                    }),
            );
        }
    });
    symbols
}

fn compare_members(
    source: &str,
    source_parse: &ParseResult,
    sorted: &str,
    sorted_parse: &ParseResult,
) -> Result<(), SortRefusal> {
    if sorted_parse.tree.root_node().has_error() || !sorted_parse.errors.is_empty() {
        return Err(SortRefusal::Unverified(format!(
            "it has syntax errors: {}",
            describe_errors(&sorted_parse.errors)
        )));
    }
    let before = object_contents(source, source_parse)?;
    let after = object_contents(sorted, sorted_parse)?;
    if before.len() != after.len() {
        return Err(SortRefusal::Unverified(
            "the number of objects changed".to_string(),
        ));
    }
    for ((header, members), (sorted_header, sorted_members)) in before.iter().zip(&after) {
        if header != sorted_header || members != sorted_members {
            return Err(SortRefusal::Unverified(format!(
                "a member of `{}` changed",
                header.lines().next().unwrap_or_default().trim()
            )));
        }
    }
    Ok(())
}

/// An object's header and [`BodyLayout::contents`].
type ObjectContents<'a> = (&'a str, Vec<Vec<&'a str>>);

fn object_contents<'a>(
    text: &'a str,
    parsed: &ParseResult,
) -> Result<Vec<ObjectContents<'a>>, SortRefusal> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    Ok(objects(&parsed.tree)?
        .into_iter()
        .map(|object| {
            let header_end = object
                .child_by_field_name("body")
                .map_or(object.end_byte(), |body| body.start_byte());
            (
                &text[object.start_byte()..header_end],
                BodyLayout::read(object, text, &lines).contents(),
            )
        })
        .collect())
}

#[cfg(test)]
mod malformed_tests {
    use super::tests::sort;
    use super::SortRefusal;

    /// Found by `property_sort_members::mutated_fixture_sort_is_idempotent`.
    /// A swapped pair of lines puts a field's `}` before the `fields` block's
    /// `{`. The object body still spans brace line to brace line, so the member
    /// split ran over text whose brace nesting it had already lost, treating a
    /// field-level `trigger` as an object member and scattering the block.
    /// Refuse the whole file instead.
    #[test]
    fn declines_a_file_that_does_not_parse() {
        let input = "\
table 50130 \"Work Order Staging\"
{
    DataClassification = CustomerContent;

    fields
        }
        field(1; \"No.\"; Code[20])
        {
            trigger OnValidate()
            begin
            end;
        }
    {
    }

    procedure GetJournalData(): Text
    begin
    end;
}
";
        assert!(matches!(sort(input), Err(SortRefusal::SyntaxErrors(_))));
    }
}

#[cfg(test)]
mod multi_object_tests {
    use super::tests::sort;

    /// Re-parsing the sorted text must yield the same object count with no
    /// syntax errors: a member moved across an object boundary shows up here
    /// even when the line multiset is unchanged.
    fn assert_reparses_with(source: &str, objects: usize) {
        let parsed = crate::parser::AlParser::parse_quick(source);
        assert!(
            parsed.errors.is_empty(),
            "re-parse errors: {:?}",
            parsed.errors
        );
        let mut cursor = parsed.tree.root_node().walk();
        let found = parsed
            .tree
            .root_node()
            .children(&mut cursor)
            .filter(|node| node.kind() == "object_declaration")
            .count();
        assert_eq!(found, objects, "object count changed");
    }

    #[test]
    fn two_objects_each_keep_their_own_members() {
        let input = "codeunit 50100 A\n\
                     {\n\
                     \x20   procedure Zebra()\n\
                     \x20   begin\n\
                     \x20   end;\n\
                     \n\
                     \x20   procedure Mango()\n\
                     \x20   begin\n\
                     \x20   end;\n\
                     }\n\
                     \n\
                     codeunit 50101 B\n\
                     {\n\
                     \x20   procedure Delta()\n\
                     \x20   begin\n\
                     \x20   end;\n\
                     \n\
                     \x20   procedure Alpha()\n\
                     \x20   begin\n\
                     \x20   end;\n\
                     }\n";
        // The blank line between two members stays between them when the
        // members swap.
        let expected = "codeunit 50100 A\n\
                        {\n\
                        \x20   procedure Mango()\n\
                        \x20   begin\n\
                        \x20   end;\n\
                        \n\
                        \x20   procedure Zebra()\n\
                        \x20   begin\n\
                        \x20   end;\n\
                        }\n\
                        \n\
                        codeunit 50101 B\n\
                        {\n\
                        \x20   procedure Alpha()\n\
                        \x20   begin\n\
                        \x20   end;\n\
                        \n\
                        \x20   procedure Delta()\n\
                        \x20   begin\n\
                        \x20   end;\n\
                        }\n";

        let sorted = sort(input).expect("should sort");

        assert_eq!(sorted, expected);
        assert_reparses_with(&sorted, 2);
    }

    #[test]
    fn three_objects_are_sorted_independently() {
        let input = "codeunit 50100 A\n\
                     {\n\
                     \x20   procedure Zulu()\n\
                     \x20   begin\n\
                     \x20   end;\n\
                     }\n\
                     \n\
                     codeunit 50101 B\n\
                     {\n\
                     \x20   procedure Yankee()\n\
                     \x20   begin\n\
                     \x20   end;\n\
                     \n\
                     \x20   procedure Bravo()\n\
                     \x20   begin\n\
                     \x20   end;\n\
                     }\n\
                     \n\
                     codeunit 50102 C\n\
                     {\n\
                     \x20   procedure Xray()\n\
                     \x20   begin\n\
                     \x20   end;\n\
                     \n\
                     \x20   procedure Charlie()\n\
                     \x20   begin\n\
                     \x20   end;\n\
                     }\n";
        let expected = "codeunit 50100 A\n\
                        {\n\
                        \x20   procedure Zulu()\n\
                        \x20   begin\n\
                        \x20   end;\n\
                        }\n\
                        \n\
                        codeunit 50101 B\n\
                        {\n\
                        \x20   procedure Bravo()\n\
                        \x20   begin\n\
                        \x20   end;\n\
                        \n\
                        \x20   procedure Yankee()\n\
                        \x20   begin\n\
                        \x20   end;\n\
                        }\n\
                        \n\
                        codeunit 50102 C\n\
                        {\n\
                        \x20   procedure Charlie()\n\
                        \x20   begin\n\
                        \x20   end;\n\
                        \n\
                        \x20   procedure Xray()\n\
                        \x20   begin\n\
                        \x20   end;\n\
                        }\n";

        let sorted = sort(input).expect("should sort");

        assert_eq!(sorted, expected);
        assert_reparses_with(&sorted, 3);
    }

    #[test]
    fn braces_in_strings_and_comments_do_not_move_an_object_boundary() {
        let input = "codeunit 50100 A\n\
                     {\n\
                     \x20   procedure Zebra()\n\
                     \x20   begin\n\
                     \x20       Message('}');\n\
                     \x20   end;\n\
                     \n\
                     \x20   procedure Alpha()\n\
                     \x20   begin\n\
                     \x20       // }\n\
                     \x20   end;\n\
                     }\n\
                     \n\
                     codeunit 50101 B\n\
                     {\n\
                     \x20   procedure Yankee()\n\
                     \x20   begin\n\
                     \x20       Message('{');\n\
                     \x20   end;\n\
                     \n\
                     \x20   procedure Bravo()\n\
                     \x20   begin\n\
                     \x20   end;\n\
                     }\n";
        let expected = "codeunit 50100 A\n\
                        {\n\
                        \x20   procedure Alpha()\n\
                        \x20   begin\n\
                        \x20       // }\n\
                        \x20   end;\n\
                        \n\
                        \x20   procedure Zebra()\n\
                        \x20   begin\n\
                        \x20       Message('}');\n\
                        \x20   end;\n\
                        }\n\
                        \n\
                        codeunit 50101 B\n\
                        {\n\
                        \x20   procedure Bravo()\n\
                        \x20   begin\n\
                        \x20   end;\n\
                        \n\
                        \x20   procedure Yankee()\n\
                        \x20   begin\n\
                        \x20       Message('{');\n\
                        \x20   end;\n\
                        }\n";

        let sorted = sort(input).expect("should sort");

        assert_eq!(sorted, expected);
        assert_reparses_with(&sorted, 2);
    }

    #[test]
    fn a_table_and_a_page_in_one_file_keep_their_sections() {
        let input = "table 50100 MyTable\n\
                     {\n\
                     \x20   fields\n\
                     \x20   {\n\
                     \x20       field(1; Code; Code[20]) { }\n\
                     \x20   }\n\
                     \n\
                     \x20   procedure Zebra()\n\
                     \x20   begin\n\
                     \x20   end;\n\
                     \n\
                     \x20   procedure Alpha()\n\
                     \x20   begin\n\
                     \x20   end;\n\
                     }\n\
                     \n\
                     page 50100 MyPage\n\
                     {\n\
                     \x20   procedure Yankee()\n\
                     \x20   begin\n\
                     \x20   end;\n\
                     \n\
                     \x20   procedure Bravo()\n\
                     \x20   begin\n\
                     \x20   end;\n\
                     }\n";

        let sorted = sort(input).expect("should sort");

        let table_end = sorted.find("page 50100").expect("page missing");
        let alpha = sorted.find("procedure Alpha").expect("Alpha missing");
        let zebra = sorted.find("procedure Zebra").expect("Zebra missing");
        let bravo = sorted.find("procedure Bravo").expect("Bravo missing");
        let yankee = sorted.find("procedure Yankee").expect("Yankee missing");
        assert!(alpha < zebra && zebra < table_end, "{sorted}");
        assert!(table_end < bravo && bravo < yankee, "{sorted}");
        // The preamble stays ahead of the procedures. alc 18.1 rejects
        // `fields` after a procedure with AL0926.
        let fields = sorted.find("fields").expect("fields missing");
        assert!(fields < alpha, "{sorted}");
        assert_reparses_with(&sorted, 2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn sort(text: &str) -> Result<String, SortRefusal> {
        sort_members::<&str>(text, &[])
    }

    fn procedure_names(text: &str) -> Vec<String> {
        text.lines()
            .filter_map(|line| line.split_once("procedure ")?.1.split_once('('))
            .map(|(name, _)| name.to_string())
            .collect()
    }

    #[test]
    fn doc_comment_moves_with_member() {
        let input = "codeunit 50100 C\n{\n    procedure Zebra() begin end;\n\n    /// <summary>Alpha doc.</summary>\n    procedure Alpha() begin end;\n}\n";
        let expected = "codeunit 50100 C\n{\n    /// <summary>Alpha doc.</summary>\n    procedure Alpha() begin end;\n\n    procedure Zebra() begin end;\n}\n";
        assert_eq!(sort(input).expect("should sort"), expected);
    }

    /// Object properties come before the members. alc 18.1 rejects a
    /// property written after a procedure (AL0104).
    #[test]
    fn properties_stay_ahead_of_members() {
        let input = "codeunit 50100 C\n{\n    Access = Public;\n\n    procedure Zebra() begin end;\n\n    var\n        X: Integer;\n\n    trigger OnRun() begin end;\n}\n";
        let sorted = sort(input).expect("should sort");
        let access = sorted.find("Access").expect("Access missing");
        let var = sorted.find("    var").expect("var missing");
        let trigger = sorted.find("trigger OnRun").expect("trigger missing");
        let zebra = sorted.find("procedure Zebra").expect("Zebra missing");
        assert!(access < var && var < trigger && trigger < zebra, "{sorted}");
    }

    #[test]
    fn sort_members_procedures_sorted_alphabetically() {
        let input = r#"codeunit 50100 "My Codeunit"
{
    procedure Zebra()
    begin
        Message('z');
    end;

    procedure Apple()
    begin
        Message('a');
    end;

    procedure Mango()
    begin
        Message('m');
    end;
}
"#;
        let result = sort(input).expect("should sort");
        let apple_pos = result.find("procedure Apple").expect("should have Apple");
        let mango_pos = result.find("procedure Mango").expect("should have Mango");
        let zebra_pos = result.find("procedure Zebra").expect("should have Zebra");
        assert!(apple_pos < mango_pos, "Apple before Mango");
        assert!(mango_pos < zebra_pos, "Mango before Zebra");
    }

    #[test]
    fn the_blank_line_between_members_stays_between_them() {
        let input = "codeunit 50100 Probe\n{\n    procedure Zebra()\n    begin\n    end;\n\n    procedure Mango()\n    begin\n    end;\n}\n";
        let result = sort(input).expect("should sort");
        assert_eq!(
            result,
            "codeunit 50100 Probe\n{\n    procedure Mango()\n    begin\n    end;\n\n    procedure Zebra()\n    begin\n    end;\n}\n"
        );
    }

    /// Non-whitespace characters, sorted — sorting is a reordering, so this
    /// multiset must be identical before and after.
    fn content_multiset(s: &str) -> Vec<char> {
        let mut v: Vec<char> = s.chars().filter(|c| !c.is_whitespace()).collect();
        v.sort_unstable();
        v
    }

    #[test]
    fn procedures_with_local_vars_keep_their_bodies() {
        // A procedure's local `var` section used to be treated as an
        // object-level member start. That split each procedure into a bodiless
        // header plus an orphaned `var` member — and since only one `var`
        // member was kept, every other one was silently discarded.
        let input = "\
codeunit 50104 \"T\"
{
    var
        GlobalCounter: Integer;

    procedure Zed()
    var
        LocalVar: Integer;
    begin
        LocalVar := 1;
        GlobalCounter += LocalVar;
    end;

    procedure Alpha()
    var
        Other: Text;
    begin
        Other := 'x';
    end;
}
";
        let out = sort(input).expect("should sort");
        assert_eq!(
            content_multiset(input),
            content_multiset(&out),
            "sorting dropped content:\n{out}"
        );
        assert!(out.contains("GlobalCounter: Integer;"), "{out}");

        let alpha = out.find("procedure Alpha()").expect("Alpha present");
        let zed = out.find("procedure Zed()").expect("Zed present");
        assert!(alpha < zed, "Alpha must sort before Zed:\n{out}");
        let alpha_body = &out[alpha..zed];
        assert!(
            alpha_body.contains("Other: Text;") && alpha_body.contains("Other := 'x';"),
            "Alpha lost its local var / body:\n{out}"
        );
        let zed_body = &out[zed..];
        assert!(
            zed_body.contains("LocalVar: Integer;") && zed_body.contains("LocalVar := 1;"),
            "Zed lost its local var / body:\n{out}"
        );
    }

    #[test]
    fn crlf_line_endings_are_preserved() {
        // `str::lines` drops the `\r`; rejoining with `\n` would turn a member
        // sort on a Windows checkout into a whole-file line-ending diff.
        let input =
            "codeunit 50100 T\r\n{\r\n    procedure Zed() begin end;\r\n\r\n    procedure Alpha() begin end;\r\n}\r\n";
        let out = sort(input).expect("should sort");
        assert!(out.contains("\r\n"), "CRLF must survive:\n{out:?}");
        assert!(
            !out.replace("\r\n", "").contains('\n'),
            "no bare LF may remain in a CRLF document:\n{out:?}"
        );
        assert!(
            out.find("Alpha").unwrap() < out.find("Zed").unwrap(),
            "{out}"
        );

        // An LF document stays LF.
        let lf = "codeunit 50100 T\n{\n    procedure Zed() begin end;\n\n    procedure Alpha() begin end;\n}\n";
        let lf_out = sort(lf).expect("should sort");
        assert!(
            !lf_out.contains('\r'),
            "LF document must not gain CR:\n{lf_out:?}"
        );
    }

    #[test]
    fn single_line_body_lets_a_later_var_block_hoist() {
        // `procedure A() begin end;` opens and closes its body on one line, so
        // the object-level `var` after it is not that procedure's locals.
        let input = "\
codeunit 50100 T
{
    procedure Zed() begin end;

    var
        G: Integer;
}
";
        let out = sort(input).expect("should sort");
        assert_eq!(
            content_multiset(input),
            content_multiset(&out),
            "sorting dropped content:\n{out}"
        );
        assert!(
            out.find("var").unwrap() < out.find("procedure Zed").unwrap(),
            "the object-level var block must hoist above the procedures:\n{out}"
        );
    }

    #[test]
    fn sorting_is_always_a_pure_reordering() {
        let cases = [
            "codeunit 50100 T\n{\n}\n",
            "codeunit 50100 T\n{\n    /* procedure Fake()\n       var x: Integer;\n    */\n    procedure B() begin end;\n    procedure A() begin end;\n}\n",
            "codeunit 50100 T\n{\n    procedure B()\n    begin\n        Message('var');\n    end;\n\n    procedure A() begin end;\n}\n",
            "table 50100 T\n{\n    fields\n    {\n        field(1; A; Integer) { }\n    }\n\n    var\n        G: Integer;\n\n    procedure B()\n    var\n        L: Integer;\n    begin\n    end;\n\n    procedure A() begin end;\n}\n",
            "interface IThing\n{\n    procedure Zed(): Text;\n    procedure Alpha();\n}\n",
        ];
        for input in cases {
            let Ok(out) = sort(input) else {
                continue;
            };
            assert_eq!(
                content_multiset(input),
                content_multiset(&out),
                "sorting dropped content for {input:?}:\n{out}"
            );
            let twice = sort(&out).expect("second pass must still sort");
            assert_eq!(out, twice, "sorting is not idempotent for {input:?}");
        }
    }

    #[test]
    fn multi_line_attribute_stays_attached_to_its_procedure() {
        // A multi-line [EventSubscriber(...)] used to be split from its
        // procedure, leaving the attribute orphaned after sorting (which
        // silently unbinds the subscriber).
        let input = "\
codeunit 50100 T
{
    procedure Zebra()
    begin
    end;

    [EventSubscriber(ObjectType::Table, Database::Customer, 'OnAfterInsertEvent',
        '', false, false)]
    local procedure Alpha()
    begin
    end;
}
";
        let out = sort(input).expect("should sort");
        assert_eq!(
            content_multiset(input),
            content_multiset(&out),
            "sorting dropped content:\n{out}"
        );
        let attr = out.find("[EventSubscriber").expect("attribute present");
        let attr_close = out.find("false, false)]").expect("attribute close present");
        let alpha = out.find("local procedure Alpha").expect("Alpha present");
        let zebra = out.find("procedure Zebra").expect("Zebra present");
        assert!(
            attr < attr_close && attr_close < alpha,
            "attribute must immediately precede Alpha:\n{out}"
        );
        assert!(alpha < zebra, "Alpha must sort before Zebra:\n{out}");
        assert!(
            !out[alpha..zebra].contains('['),
            "no attribute fragment may sit between Alpha's header and Zebra:\n{out}"
        );
    }

    #[test]
    fn single_line_attribute_stays_attached_to_its_procedure() {
        let input = "\
codeunit 50100 T
{
    procedure Zebra()
    begin
    end;

    [IntegrationEvent(false, false)]
    procedure Alpha()
    begin
    end;
}
";
        let out = sort(input).expect("should sort");
        assert_eq!(content_multiset(input), content_multiset(&out), "{out}");
        let attr = out.find("[IntegrationEvent").expect("attribute present");
        let alpha = out.find("procedure Alpha").expect("Alpha present");
        let zebra = out.find("procedure Zebra").expect("Zebra present");
        assert!(
            attr < alpha && alpha < zebra,
            "attribute must precede Alpha, which sorts before Zebra:\n{out}"
        );
    }

    #[test]
    fn protected_var_block_hoists_with_var_blocks() {
        let input = "\
codeunit 50100 T
{
    procedure Zebra()
    begin
    end;

    protected var
        SharedState: Integer;
}
";
        let out = sort(input).expect("should sort");
        assert_eq!(content_multiset(input), content_multiset(&out), "{out}");
        let pv = out.find("protected var").expect("protected var present");
        let zebra = out.find("procedure Zebra").expect("Zebra present");
        assert!(
            pv < zebra,
            "protected var must hoist above procedures:\n{out}"
        );
        assert!(
            out[pv..zebra].contains("SharedState: Integer;"),
            "protected var must keep its declarations:\n{out}"
        );
    }

    #[test]
    fn var_and_protected_var_blocks_hoist_together_in_source_order() {
        // An object may legally declare both a `protected var` and a plain
        // `var` block. Both must hoist above triggers/procedures as a unit,
        // preserving their relative source order (protected-first here).
        let input = "\
codeunit 50100 T
{
    procedure Zebra()
    begin
    end;

    protected var
        SharedState: Integer;

    procedure Alpha()
    begin
    end;

    var
        PrivateState: Integer;
}
";
        let out = sort(input).expect("should sort");
        assert_eq!(content_multiset(input), content_multiset(&out), "{out}");

        let pv = out.find("protected var").expect("protected var present");
        let plain = out.find("\n    var").expect("plain var present") + 1;
        let alpha = out.find("procedure Alpha").expect("Alpha present");
        let zebra = out.find("procedure Zebra").expect("Zebra present");

        assert!(
            pv < plain,
            "blocks must keep their relative source order (protected first):\n{out}"
        );
        assert!(
            plain < alpha && plain < zebra,
            "both var blocks must hoist above every procedure:\n{out}"
        );
        assert!(
            out[pv..plain].contains("SharedState: Integer;"),
            "protected var must keep its declarations:\n{out}"
        );
        assert!(
            out[plain..alpha.min(zebra)].contains("PrivateState: Integer;"),
            "plain var must keep its declarations:\n{out}"
        );
        assert!(
            alpha < zebra,
            "procedures still sort alphabetically:\n{out}"
        );
    }

    #[test]
    fn internal_local_procedure_is_a_member_start() {
        let input = "\
codeunit 50100 T
{
    internal local procedure Zebra()
    begin
    end;

    procedure Alpha()
    begin
    end;
}
";
        let out = sort(input).expect("should sort");
        assert_eq!(content_multiset(input), content_multiset(&out), "{out}");
        let alpha = out.find("procedure Alpha").expect("Alpha present");
        let zebra = out
            .find("internal local procedure Zebra")
            .expect("Zebra present");
        assert!(alpha < zebra, "Alpha must sort before Zebra:\n{out}");
    }

    #[test]
    fn sort_members_var_block_stays_first() {
        let input = r#"codeunit 50100 "My Codeunit"
{
    procedure DoSomething()
    begin
    end;

    var
        x: Integer;
}
"#;
        let result = sort(input).expect("should sort");
        let var_pos = result.find("    var").expect("should have var");
        let proc_pos = result.find("    procedure").expect("should have procedure");
        assert!(var_pos < proc_pos, "var block must precede procedures");
    }

    #[test]
    fn sort_members_triggers_before_procedures() {
        let input = r#"table 50100 "My Table"
{
    procedure MyProc()
    begin
    end;

    trigger OnInsert()
    begin
    end;
}
"#;
        let result = sort(input).expect("should sort");
        let trigger_pos = result
            .find("    trigger OnInsert")
            .expect("should have trigger");
        let proc_pos = result
            .find("    procedure MyProc")
            .expect("should have procedure");
        assert!(trigger_pos < proc_pos, "triggers must precede procedures");
    }

    #[test]
    fn sort_members_already_sorted_unchanged() {
        let input = r#"codeunit 50100 "My Codeunit"
{
    procedure Apple()
    begin
    end;

    procedure Zebra()
    begin
    end;
}
"#;
        let result = sort(input).expect("should sort");
        assert!(result.contains("procedure Apple"));
        assert!(result.contains("procedure Zebra"));
        let apple_pos = result.find("procedure Apple").unwrap();
        let zebra_pos = result.find("procedure Zebra").unwrap();
        assert!(apple_pos < zebra_pos, "Apple still before Zebra");
    }

    #[test]
    fn sort_members_case_insensitive_sort() {
        let input = r#"codeunit 50100 "My Codeunit"
{
    procedure zProc()
    begin
    end;

    procedure AProc()
    begin
    end;
}
"#;
        let result = sort(input).expect("should sort");
        let a_pos = result.find("procedure AProc").unwrap();
        let z_pos = result.find("procedure zProc").unwrap();
        assert!(a_pos < z_pos, "AProc before zProc (case-insensitive)");
    }

    #[test]
    fn code_outside_an_object_is_refused() {
        assert!(sort("procedure Foo()\nbegin\nend;").is_err());
        assert_eq!(sort("// notes only\n").as_deref(), Ok("// notes only\n"));
        assert_eq!(sort("").as_deref(), Ok(""));
    }

    #[test]
    fn sort_members_string_literal_brace_does_not_corrupt_depth() {
        // The Caption property contains `{` and `}` inside a single-quoted string.
        // Without the fix, depth would be thrown off and the procedure body would
        // not be correctly identified as a complete member.
        let input = r#"codeunit 50100 "My Codeunit"
{
    procedure Zebra()
    begin
        Message('Value: {0}', x);
    end;

    procedure Apple()
    begin
        Message('a');
    end;
}
"#;
        let result = sort(input).expect("should sort");
        let apple_pos = result.find("procedure Apple").expect("Apple missing");
        let zebra_pos = result.find("procedure Zebra").expect("Zebra missing");
        assert!(
            apple_pos < zebra_pos,
            "Apple must come before Zebra after sort"
        );
    }

    #[test]
    fn sort_members_double_quoted_brace_does_not_corrupt_depth() {
        let input = r#"codeunit 50100 "My Codeunit"
{
    procedure Zebra()
    var
        x: Record "Table {Name}";
    begin
    end;

    procedure Apple()
    begin
    end;
}
"#;
        let result = sort(input).expect("should sort");
        let apple_pos = result.find("procedure Apple").expect("Apple missing");
        let zebra_pos = result.find("procedure Zebra").expect("Zebra missing");
        assert!(
            apple_pos < zebra_pos,
            "Apple must come before Zebra after sort"
        );
    }

    #[test]
    fn sort_members_escaped_single_quote_in_string() {
        let input = r#"codeunit 50100 "My Codeunit"
{
    procedure Zebra()
    begin
        Message('It''s {not} a brace issue');
    end;

    procedure Apple()
    begin
    end;
}
"#;
        let result = sort(input).expect("should sort");
        let apple_pos = result.find("procedure Apple").expect("Apple missing");
        let zebra_pos = result.find("procedure Zebra").expect("Zebra missing");
        assert!(
            apple_pos < zebra_pos,
            "Apple must come before Zebra after sort"
        );
    }

    #[test]
    fn a_brace_on_the_line_of_a_member_is_refused() {
        let open_on_header = "\
codeunit 50100 T {
    procedure Zebra()
    begin
    end;

    procedure Alpha()
    begin
    end;
}
";
        assert_eq!(
            procedure_names(&sort(open_on_header).expect("should sort")),
            ["Alpha", "Zebra"]
        );

        let close_after_code = "\
codeunit 50100 T
{
    procedure Zebra()
    begin
    end;

    procedure Alpha()
    begin
    end; }
";
        assert_eq!(sort(close_after_code), Err(SortRefusal::SharedLine(9)));
    }

    #[test]
    fn triggers_sort_alphabetically() {
        let input = "\
table 50100 T
{
    trigger OnModify()
    begin
    end;

    trigger OnDelete()
    begin
    end;

    trigger OnInsert()
    begin
    end;
}
";
        let expected = "\
table 50100 T
{
    trigger OnDelete()
    begin
    end;

    trigger OnInsert()
    begin
    end;

    trigger OnModify()
    begin
    end;
}
";
        assert_eq!(sort(input).as_deref(), Ok(expected));
    }

    #[test]
    fn overloads_keep_their_source_order() {
        let input = "\
codeunit 50100 T
{
    procedure Run(Z: Integer)
    begin
    end;

    procedure Run(A: Text)
    begin
    end;

    procedure Alpha()
    begin
    end;
}
";
        let expected = "\
codeunit 50100 T
{
    procedure Alpha()
    begin
    end;

    procedure Run(Z: Integer)
    begin
    end;

    procedure Run(A: Text)
    begin
    end;
}
";
        assert_eq!(sort(input).as_deref(), Ok(expected));
    }

    #[test]
    fn a_trigger_inside_a_field_stays_in_its_field() {
        let input = "\
table 50100 T
{
    fields
    {
        field(1; \"No.\"; Code[20])
        {
            trigger OnValidate()
            begin
            end;
        }
    }

    trigger OnModify()
    begin
    end;

    trigger OnInsert()
    begin
    end;
}
";
        // `fields` stays first: alc 18.1 rejects it after a trigger (AL0926).
        let expected = "\
table 50100 T
{
    fields
    {
        field(1; \"No.\"; Code[20])
        {
            trigger OnValidate()
            begin
            end;
        }
    }

    trigger OnInsert()
    begin
    end;

    trigger OnModify()
    begin
    end;
}
";
        assert_eq!(sort(input).as_deref(), Ok(expected));
    }

    #[test]
    fn a_three_line_attribute_moves_with_its_procedure() {
        let input = "\
codeunit 50100 T
{
    procedure Mango()
    begin
    end;

    [EventSubscriber(ObjectType::Table, Database::Customer,
        'OnAfterInsertEvent',
        '', false, false)]
    local procedure Zebra()
    begin
    end;

    procedure Alpha()
    begin
    end;
}
";
        let expected = "\
codeunit 50100 T
{
    procedure Alpha()
    begin
    end;

    procedure Mango()
    begin
    end;

    [EventSubscriber(ObjectType::Table, Database::Customer,
        'OnAfterInsertEvent',
        '', false, false)]
    local procedure Zebra()
    begin
    end;
}
";
        assert_eq!(sort(input).as_deref(), Ok(expected));
    }

    #[test]
    fn a_comment_between_an_attribute_and_its_procedure_keeps_them_together() {
        let input = "\
codeunit 50100 T
{
    [Test]
    // Scenario: the attribute and the procedure stay one member.
    procedure Zebra()
    begin
    end;

    procedure Alpha()
    begin
    end;
}
";
        let expected = "\
codeunit 50100 T
{
    procedure Alpha()
    begin
    end;

    [Test]
    // Scenario: the attribute and the procedure stay one member.
    procedure Zebra()
    begin
    end;
}
";
        assert_eq!(sort(input).as_deref(), Ok(expected));
    }

    #[test]
    fn a_var_section_with_a_declaration_on_its_header_line_hoists() {
        let input = "\
codeunit 50100 T
{
    procedure Zebra()
    begin
    end;

    protected var Shared: Integer;

    procedure Mango()
    begin
    end;

    var Counter: Integer;
}
";
        let expected = "\
codeunit 50100 T
{
    protected var Shared: Integer;

    var Counter: Integer;

    procedure Mango()
    begin
    end;

    procedure Zebra()
    begin
    end;
}
";
        assert_eq!(sort(input).as_deref(), Ok(expected));
    }

    /// A directive directly in the object body decides which members compile.
    /// Either side of the directive is compiled in another build, so `A` must
    /// not move in front of it.
    #[test]
    fn a_member_stays_on_its_side_of_a_directive() {
        let input = "codeunit 50100 Test\n{\n#if FEATURE\n    procedure Z()\n    begin\n    end;\n#endif\n\n    procedure C()\n    begin\n    end;\n\n    procedure A()\n    begin\n    end;\n}\n";
        for symbols in [&[][..], &["FEATURE"][..]] {
            let sorted = sort_members(input, symbols).expect("should sort");
            assert_eq!(
                sorted,
                "codeunit 50100 Test\n{\n#if FEATURE\n    procedure Z()\n    begin\n    end;\n#endif\n\n    procedure A()\n    begin\n    end;\n\n    procedure C()\n    begin\n    end;\n}\n"
            );
        }
    }

    /// A directive inside a member body is not a direct child of the object body,
    /// so the member keeps it and moves with it.
    #[test]
    fn directive_inside_a_body_moves_with_its_member() {
        let input = "codeunit 50100 Test\n{\n    procedure B()\n    begin\n#if FEATURE\n        Message('x');\n#endif\n    end;\n\n    procedure A()\n    begin\n    end;\n}\n";
        let sorted = sort(input).expect("should sort");
        let lines: Vec<&str> = sorted.lines().collect();
        let b = lines
            .iter()
            .position(|l| *l == "    procedure B()")
            .expect("B missing");
        let a = lines
            .iter()
            .position(|l| *l == "    procedure A()")
            .expect("A missing");
        assert!(a < b, "{sorted}");
        let begin = b + lines[b..]
            .iter()
            .position(|l| *l == "    begin")
            .expect("begin missing");
        let end = b + lines[b..]
            .iter()
            .position(|l| *l == "    end;")
            .expect("end missing");
        for line in ["#if FEATURE", "Message('x');", "#endif"] {
            let at = b + lines[b..]
                .iter()
                .position(|l| l.trim() == line)
                .expect("line missing");
            assert!(begin < at && at < end, "{sorted}");
        }
    }

    /// `[` starts a line here without starting an attribute.
    #[test]
    fn a_wrapped_list_stays_in_its_procedure() {
        let input = "codeunit 50100 Probe\n{\n    procedure Z(I: Integer): Boolean\n    begin\n        exit(I in\n            [1, 2]);\n    end;\n}\n";
        assert_eq!(sort(input).as_deref(), Ok(input));

        let input = input.replace(
            "    end;\n}\n",
            "    end;\n\n    procedure A()\n    begin\n    end;\n}\n",
        );
        assert_eq!(
            sort(&input).as_deref(),
            Ok("codeunit 50100 Probe\n{\n    procedure A()\n    begin\n    end;\n\n    procedure Z(I: Integer): Boolean\n    begin\n        exit(I in\n            [1, 2]);\n    end;\n}\n")
        );
    }

    #[test]
    fn a_doc_comment_in_a_body_stays_in_its_procedure() {
        let input = "codeunit 50100 Probe\n{\n    procedure Z(): Integer\n    begin\n        /// the default\n        exit(1);\n    end;\n\n    procedure A()\n    begin\n    end;\n}\n";
        assert_eq!(
            sort(input).as_deref(),
            Ok("codeunit 50100 Probe\n{\n    procedure A()\n    begin\n    end;\n\n    procedure Z(): Integer\n    begin\n        /// the default\n        exit(1);\n    end;\n}\n")
        );
    }

    #[test]
    fn members_sort_between_nested_directives() {
        let procedure = |name: &str| format!("    procedure {name}()\n    begin\n    end;\n");
        let body = |names: [&str; 8]| {
            let [a, b, c, d, e, f, g, h] = names.map(procedure);
            format!("codeunit 50100 Probe\n{{\n{a}\n{b}\n#if not CLEAN27\n\n{c}\n{d}\n#if CLEAN26\n\n{e}\n{f}\n#endif\n\n#endif\n\n{g}\n{h}}}\n")
        };
        let input = body(["H", "G", "F", "E", "D", "C", "B", "A"]);
        let expected = body(["G", "H", "E", "F", "C", "D", "A", "B"]);
        // Without CLEAN26 the inner branch is inactive text and stays as it is.
        let inactive = body(["G", "H", "E", "F", "D", "C", "A", "B"]);
        assert_eq!(
            sort_members(&input, &["CLEAN26"]).as_deref(),
            Ok(expected.as_str())
        );
        assert_eq!(sort(&input).as_deref(), Ok(inactive.as_str()));
    }

    /// One half of a directive pair sits in a member and the other half
    /// outside, so the member has to stay where it is.
    #[test]
    fn a_member_that_opens_a_directive_block_stays() {
        let input = "codeunit 50100 Probe\n{\n    procedure Z()\n    begin\n#pragma warning disable AA0001\n    end;\n\n    procedure Y()\n    begin\n#pragma warning restore AA0001\n    end;\n\n    procedure B()\n    begin\n    end;\n\n    procedure A()\n    begin\n    end;\n}\n";
        assert_eq!(
            procedure_names(&sort(input).expect("should sort")),
            ["Z", "Y", "A", "B"]
        );
    }

    #[test]
    fn comments_stay_with_the_member_they_are_attached_to() {
        let input = "codeunit 50100 Probe\n{\n    // General notes.\n\n    // About Z.\n    procedure Z()\n    begin\n    end; // end of Z\n    // Under Z.\n\n    // About A,\n    // two lines.\n    [Obsolete('Use Z',\n        '27.0')]\n    // Between.\n    procedure A()\n    begin\n    end;\n    // Last.\n}\n";
        assert_eq!(
            sort(input).as_deref(),
            Ok("codeunit 50100 Probe\n{\n    // General notes.\n\n    // About A,\n    // two lines.\n    [Obsolete('Use Z',\n        '27.0')]\n    // Between.\n    procedure A()\n    begin\n    end;\n    // Last.\n\n    // About Z.\n    procedure Z()\n    begin\n    end; // end of Z\n    // Under Z.\n}\n")
        );
    }

    #[test]
    fn each_line_keeps_its_own_ending() {
        let input = "codeunit 50100 Probe\r\n{\n    procedure B()\r\n    begin\n    end;\r\n\n    procedure A()\n    begin\r\n    end;\n}";
        assert_eq!(
            sort(input).as_deref(),
            Ok("codeunit 50100 Probe\r\n{\n    procedure A()\n    begin\r\n    end;\n\n    procedure B()\r\n    begin\n    end;\r\n}")
        );
    }

    /// The comparison has to see a statement that left its member, a member in
    /// another object and a member on the other side of a directive.
    #[test]
    fn the_comparison_finds_moved_code() {
        let source = "codeunit 1 A\n{\n    procedure X()\n    begin\n        Foo();\n    end;\n\n#pragma warning disable AA0001\n    procedure Y()\n    begin\n    end;\n}\n\ncodeunit 2 B\n{\n}\n";
        let x = "    procedure X()\n    begin\n        Foo();\n    end;\n";
        let y = "    procedure Y()\n    begin\n    end;\n";
        let candidates = [
            source.replace("        Foo();\n", "").replace(
                "procedure Y()\n    begin\n",
                "procedure Y()\n    begin\n        Foo();\n",
            ),
            source
                .replace(x, "")
                .replace("codeunit 2 B\n{\n", &format!("codeunit 2 B\n{{\n{x}")),
            source.replace(x, "").replace(y, &format!("{y}{x}")),
            source.replace(y, ""),
            source.replace("        Foo();\n", "        Foo(;\n"),
        ];
        let parsed = AlParser::parse_quick(source);
        assert_eq!(verify::<&str>(source, &parsed, source, &[]), Ok(()));
        for candidate in candidates {
            assert_ne!(candidate, source);
            assert!(
                matches!(
                    verify::<&str>(source, &parsed, &candidate, &[]),
                    Err(SortRefusal::Unverified(_))
                ),
                "accepted:\n{candidate}"
            );
        }
    }

    /// `SECOND` picks another header for the same body. Both builds have to
    /// keep their members.
    #[test]
    fn a_member_split_by_directives_is_compared_in_every_build() {
        let input = "codeunit 50100 Probe\n{\n    procedure C()\n    begin\n    end;\n\n#if SECOND\n    procedure Z(X: Integer)\n#else\n    procedure Z()\n#endif\n    begin\n    end;\n\n    procedure B()\n    begin\n    end;\n\n    procedure A()\n    begin\n    end;\n}\n";
        for symbols in [&[][..], &["SECOND"][..]] {
            match sort_members(input, symbols) {
                Err(_) => {}
                Ok(sorted) => {
                    let header = "#if SECOND\n    procedure Z(X: Integer)\n#else\n    procedure Z()\n#endif\n    begin\n    end;\n";
                    assert!(sorted.contains(header), "{sorted}");
                }
            }
        }
    }
}
