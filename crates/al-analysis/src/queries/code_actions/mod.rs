//! Code actions query.
//!
//! Code actions are tightly coupled with LSP diagnostic types and formatting.
//! The core logic for quick-fix edits lives here; al-lsp wraps these with
//! the full LSP CodeAction/Diagnostic types.

use std::sync::Arc;

use url::Url;

use super::{Position, Range, TextEdit, WorkspaceEdit};
use al_workspace::Workspace;

#[derive(Debug, Clone, serde::Serialize)]
pub struct CodeActionEntry {
    pub title: String,
    pub kind: CodeActionKind,
    pub edit: Option<WorkspaceEdit>,
    #[serde(rename = "isPreferred")]
    pub is_preferred: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeActionKind {
    QuickFix,
    Refactor,
    Source,
}

impl serde::Serialize for CodeActionKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let s = match self {
            Self::QuickFix => "quickfix",
            Self::Refactor => "refactor",
            Self::Source => "source",
        };
        serializer.serialize_str(s)
    }
}

#[derive(Debug, Clone)]
pub struct DiagnosticInfo {
    pub range: Range,
    pub message: String,
    pub code: Option<String>,
}

fn single_edit_ws(uri: &Url, edits: Vec<TextEdit>) -> WorkspaceEdit {
    WorkspaceEdit {
        changes: vec![(uri.clone(), edits)],
    }
}

/// Read the line and translate the LSP column once per refactor request.
/// A client can send a stale range for a line removed by an intervening edit.
#[derive(Clone, Copy)]
struct ActionCursor<'a> {
    line: &'a str,
    point: tree_sitter::Point,
}

#[derive(Clone, Copy, Default)]
struct ActionScope<'tree> {
    property: Option<tree_sitter::Node<'tree>>,
    section: Option<tree_sitter::Node<'tree>>,
    object: Option<tree_sitter::Node<'tree>>,
    procedure: Option<tree_sitter::Node<'tree>>,
}

impl<'a> ActionCursor<'a> {
    fn at(text: &'a str, position: Position) -> Option<Self> {
        let row = position.line as usize;
        let line = text.lines().nth(row)?;
        let column = al_syntax::utf16_col_to_byte_offset(line, position.character as usize);
        Some(Self {
            line,
            point: tree_sitter::Point::new(row, column),
        })
    }

    /// The usual cursor conversion clamps stale columns and split surrogate
    /// pairs. An object-wide edit needs exact endpoints in the same object.
    fn selects_object(self, text: &'a str, range: Range, object: tree_sitter::Node<'_>) -> bool {
        let Range { start, end } = range;
        if (end.line, end.character) < (start.line, start.character)
            || al_syntax::byte_col_to_utf16_col(self.line, self.point.column) != start.character
        {
            return false;
        }
        if start == end {
            return true; // scope already located the object, including its indent
        }

        let last = object.end_position();
        // A whole-line selection ends at column zero of the following
        // line, including the empty line after a file's final newline.
        if end.line as usize > last.row {
            return end.line as usize == last.row + 1
                && end.character == 0
                && text
                    .get(object.end_byte()..)
                    .and_then(|rest| rest.split_once('\n'))
                    .is_some_and(|(tail, _)| tail.trim().is_empty());
        }
        let Some(cursor) = Self::at(text, end) else {
            return false;
        };
        al_syntax::byte_col_to_utf16_col(cursor.line, cursor.point.column) == end.character
            && (node_contains_point(object, cursor.point)
                || (cursor.point.row == last.row
                    && cursor
                        .line
                        .get(last.column..cursor.point.column)
                        .is_some_and(|tail| tail.trim().is_empty())))
    }

    /// Select declarations from this exact tree. A whole-line selection
    /// starts in the indent, and a file can contain more than one object.
    fn scope(self, tree: &tree_sitter::Tree) -> ActionScope<'_> {
        let indent = self.line.len() - self.line.trim_start().len();
        let point = tree_sitter::Point::new(self.point.row, self.point.column.max(indent));
        let node = tree.root_node().descendant_for_point_range(point, point);
        let mut scope = ActionScope::default();
        for parent in std::iter::successors(node, |n| n.parent()) {
            match parent.kind() {
                "property_assignment" if scope.property.is_none() => scope.property = Some(parent),
                "object_section" if scope.section.is_none() => scope.section = Some(parent),
                "procedure_declaration" => scope.procedure = Some(parent),
                "object_declaration" => {
                    scope.object = Some(parent);
                    break;
                }
                _ => {}
            }
        }
        scope
    }
}

/// Get code actions for a range in a document.
///
/// This handles diagnostic-independent source actions (doc comment, region).
/// Diagnostic-based quick fixes are handled by `quick_fix_for_diagnostic`.
#[must_use]
pub fn source_actions(workspace: &Workspace, uri: &Url, range: Range) -> Vec<CodeActionEntry> {
    source_actions_filtered(workspace, uri, range, |_| true)
}

/// [`source_actions`] with only the producers whose kind `wants` accepts.
///
/// A producer that `wants` refuses is not called. Make Local scans every
/// indexed file, so a `quickfix` only request must not run it just to drop
/// the result. Add using is the one `QuickFix` producer here. Every other
/// producer returns `Refactor`.
pub fn source_actions_filtered(
    workspace: &Workspace,
    uri: &Url,
    range: Range,
    wants: impl Fn(CodeActionKind) -> bool,
) -> Vec<CodeActionEntry> {
    source_actions_with_targets(workspace, uri, range, wants).0
}

/// The exact buffers used by actions that edit another file. A client
/// version alone cannot detect reopening a tab or a new disk snapshot.
#[derive(Default)]
pub struct ActionTargets {
    tooltip: Option<tooltip::Candidates>,
    tooltip_index: usize,
}

enum EditInput {
    Buffer(Arc<String>),
    Disk(Arc<(String, tree_sitter::Tree)>),
}

impl ActionTargets {
    /// Check after assigning document versions, so a concurrent change
    /// cannot give an old range the new version. Skip unrelated files.
    pub fn is_current(&self, workspace: &Workspace, uri: &Url) -> bool {
        self.tooltip.as_ref().is_some_and(|set| {
            set.inputs.iter().any(|(target, _)| target == uri)
                && set
                    .inputs
                    .iter()
                    .filter(|(target, _)| target == uri)
                    .all(|(_, input)| input.is_current(workspace, uri))
        })
    }

    /// Check the entire read set only for the move, including moves within
    /// one file. Unrelated page actions survive a changed dependency.
    pub fn dependencies_current(
        &self,
        index: usize,
        workspace: &Workspace,
        mut restored: impl FnMut(&Url, &dyn Fn() -> bool) -> bool,
    ) -> bool {
        index != self.tooltip_index
            || self.tooltip.as_ref().is_none_or(|set| {
                set.inputs
                    .iter()
                    .all(|(uri, input)| restored(uri, &|| input.is_current(workspace, uri)))
                    && set.is_current(workspace)
            })
    }
}

impl EditInput {
    fn is_current(&self, workspace: &Workspace, uri: &Url) -> bool {
        match self {
            Self::Buffer(text) => workspace
                .documents
                .get_text_arc(uri)
                .is_some_and(|now| Arc::ptr_eq(text, &now)),
            Self::Disk(pair) => {
                !workspace.documents.contains(uri)
                    && uri
                        .to_file_path()
                        .ok()
                        .and_then(|path| workspace.file_index.cached_parse_entry(&path))
                        .is_some_and(|now| Arc::ptr_eq(pair, &now))
            }
        }
    }
}

/// Also retain the inputs needed to validate multi-file edits when the
/// caller computes code actions without locking the workspace.
pub fn source_actions_with_targets(
    workspace: &Workspace,
    uri: &Url,
    range: Range,
    wants: impl Fn(CodeActionKind) -> bool,
) -> (Vec<CodeActionEntry>, ActionTargets) {
    // honor the `enableCodeActions` setting (VS Code parity) at
    // the query level so both the LSP and daemon transports respect it.
    if !code_actions_enabled(workspace) {
        return Default::default();
    }
    let quick_fix = wants(CodeActionKind::QuickFix);
    let refactor = wants(CodeActionKind::Refactor);
    if !quick_fix && !refactor {
        return Default::default();
    }
    // One read of the text and its tree for every producer, so no producer
    // computes an edit from a tree of a newer version than the text.
    let Some((text, tree)) = al_source::parsing::get_or_parse(&workspace.documents, uri) else {
        return Default::default();
    };
    #[cfg(test)]
    tests_hook::after_read(workspace, uri);
    let mut actions = Vec::new();
    let mut targets = ActionTargets::default();

    let cursor = if refactor {
        ActionCursor::at(&text, range.start)
    } else {
        None
    };
    let scope = cursor.map(|c| c.scope(&tree)).unwrap_or_default();
    let ActionScope {
        procedure, object, ..
    } = scope;
    if refactor {
        if let Some(action) =
            procedure.and_then(|p| doc_region::source_action_add_doc_comment(uri, &text, p))
        {
            actions.push(action);
        }
        if range.start != range.end {
            if let Some(action) = doc_region::source_action_add_region(uri, &text, range) {
                actions.push(action);
            }
        }
    }

    if quick_fix {
        actions.extend(namespace::source_action_add_using(
            workspace, uri, &text, range,
        ));
    }
    let Some(cursor) = cursor else {
        return (actions, targets);
    };

    if let Some(action) = if_to_case::source_action_if_to_case_in(uri, &text, &tree, cursor.point) {
        actions.push(action);
    }

    if let Some(action) = with_elimination::source_action_eliminate_with_in(
        workspace,
        uri,
        &text,
        &tree,
        cursor.point,
    ) {
        actions.push(action);
    }

    if let Some(action) =
        make_local::source_action_make_local_in(workspace, uri, &text, &tree, cursor.point)
    {
        actions.push(action);
    }

    actions.extend(implement_interface::source_action_implement_interface_in(
        workspace,
        uri,
        &text,
        &tree,
        cursor.point,
    ));

    if let Some(action) = add_parens::source_action_add_parens(workspace, uri, cursor, &text, &tree)
    {
        actions.push(action);
    }

    // Only look up the owning manifest when a producer has an action.
    // Standalone buffers keep the default compiler's full feature set.
    let runtime =
        std::cell::LazyCell::new(|| workspace.file_index.runtime_for(&uri.to_file_path().ok()?));
    let supports = |major| runtime.is_none_or(|target| target >= (major, 0));
    actions.extend(
        procedure
            .and_then(|p| events::source_action_convert_event_subscriber(uri, &text, p))
            .filter(|_| supports(11)),
    );
    if let Some(action) = tooltip::move_to_table(workspace, uri, &text, &tree, scope, &mut targets)
    {
        if supports(13) {
            targets.tooltip_index = actions.len();
            actions.push(action);
        } else {
            targets.tooltip = None;
        }
    }
    actions.extend(action_ref::convert(uri, &text, scope).filter(|_| supports(10)));
    // On older clients removing explicit overrides can hide controls,
    // even when the compiler accepts an ApplicationArea on the object.
    actions.extend(
        object
            .and_then(|o| {
                application_area::source_action_set_application_area(uri, &text, o)
                    .filter(|_| cursor.selects_object(&text, range, o))
            })
            .filter(|_| supports(10)),
    );
    if let Some(layouts) = report_layout::convert(uri, &text, scope).filter(|_| supports(9)) {
        actions.extend(layouts);
    }

    (actions, targets)
}

/// Generate namespace quick-fix actions for a diagnostic (e.g. AL0185 "Type not found").
///
/// Returns one code action per candidate namespace that contains a symbol matching the
/// unresolved type name extracted from the diagnostic message.  Returns an empty `Vec` when the
/// diagnostic is not an unresolved-type error or no matching namespaced symbols are found.
pub fn namespace_quick_fix_for_diagnostic(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    diag: &DiagnosticInfo,
) -> Vec<CodeActionEntry> {
    // quick fixes are code actions too — honor the toggle.
    if !code_actions_enabled(workspace) {
        return Vec::new();
    }
    // Only handle AL0185 or diagnostics whose message indicates an unresolved type
    let is_al0185 = diag.code.as_deref() == Some("AL0185");
    let msg_matches = diag.message.contains("could not be found")
        || diag
            .message
            .contains("does not exist in the current context");

    if !is_al0185 && !msg_matches {
        return Vec::new();
    }

    let type_name = match namespace::extract_type_name_from_diagnostic(&diag.message) {
        Some(n) => n,
        None => return Vec::new(),
    };

    namespace::add_using_actions(workspace, uri, text, diag.range, Some(&type_name))
}

/// Generate a quick-fix action for a specific diagnostic code.
///
/// Only edits with a deterministic, semantics-preserving default are offered.
/// Rules such as N+1-query detection and missing `SetLoadFields` need developer
/// intent and therefore remain diagnostics rather than receiving a guessed edit.
pub fn quick_fix_for_diagnostic(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    diag: &DiagnosticInfo,
) -> Option<CodeActionEntry> {
    if !code_actions_enabled(workspace) {
        return None;
    }
    // The fixes reparse `text`. The owning app's `preprocessorSymbols` keep
    // the `#if` blocks the document tree has active.
    let symbols = uri
        .to_file_path()
        .map(|path| workspace.file_index.preprocessor_symbols_for(&path))
        .unwrap_or_default();

    if matches!(
        diag.code.as_deref(),
        Some("AL-NL010" | "AL-L005" | "AA0206")
    ) {
        let (name, edit) = unused_local_removal_edit(text, &symbols, diag)?;
        return Some(CodeActionEntry {
            title: format!("Remove unused variable '{name}'"),
            kind: CodeActionKind::QuickFix,
            edit: Some(single_edit_ws(uri, vec![edit])),
            is_preferred: true,
        });
    }

    if diag.code.as_deref() == Some(al_syntax::ALC_MISSING_SEMICOLON_CODE) {
        let edit = missing_semicolon_edit(text, &symbols, diag)?;
        return Some(CodeActionEntry {
            title: "Add missing ';'".to_string(),
            kind: CodeActionKind::QuickFix,
            edit: Some(single_edit_ws(uri, vec![edit])),
            is_preferred: true,
        });
    }

    let (title, property) = match diag.code.as_deref()? {
        "AL-NL002" => (
            "Add DataClassification = CustomerContent",
            "DataClassification = CustomerContent;",
        ),
        "AL-NL006" => ("Add ApplicationArea = All", "ApplicationArea = All;"),
        _ => return None,
    };
    let edit = annotation_edit(text, diag.range.start.line, property)?;
    Some(CodeActionEntry {
        title: title.to_string(),
        kind: CodeActionKind::QuickFix,
        edit: Some(single_edit_ws(uri, vec![edit])),
        is_preferred: true,
    })
}

/// Insert `;` at the end of the token before the AL0111 error.
///
/// Standard route checked: Microsoft's AL extension has no code fix provider for
/// AL0111 (no match in the decompiled tooling), so there is nothing to reuse.
/// The edit is offered only when the native parse tree gives the same shape that
/// produced the diagnostic, so a stale or foreign AL0111 does not get a guessed edit.
fn missing_semicolon_edit(
    text: &str,
    symbols: &[String],
    diag: &DiagnosticInfo,
) -> Option<TextEdit> {
    let line_start: usize = text
        .split_inclusive('\n')
        .take(diag.range.start.line as usize)
        .map(str::len)
        .sum();
    let line = text[line_start..].split('\n').next()?;
    let error_start =
        line_start + al_syntax::utf16_col_to_byte_offset(line, diag.range.start.character as usize);
    let parsed = al_syntax::AlParser::parse_quick_with_symbols(text, symbols);
    let insert = al_syntax::missing_semicolon_insert_byte_at(&parsed.tree, error_start)?;
    let before = &text[..insert];
    let insert_line = before.matches('\n').count();
    let insert_line_start = before.rfind('\n').map_or(0, |index| index + 1);
    let character = before[insert_line_start..].encode_utf16().count();
    let position = Position {
        line: insert_line as u32,
        character: character as u32,
    };
    Some(TextEdit {
        range: Range {
            start: position,
            end: position,
        },
        new_text: ";".to_string(),
    })
}

/// Return a semantics-preserving removal for an unused local declaration.
///
/// Native AL-NL010 diagnostics point at the declaration name. The historical
/// AL-L005 spelling and CodeCop AA0206 are accepted for compatibility, but an
/// edit is emitted only when the current native AST analysis independently
/// proves that exact local has no references. This prevents a stale or broad
/// external diagnostic from deleting a still-used declaration.
fn unused_local_removal_edit(
    text: &str,
    symbols: &[String],
    diag: &DiagnosticInfo,
) -> Option<(String, TextEdit)> {
    let parsed = al_syntax::AlParser::parse_quick_with_symbols(text, symbols);
    let syntax_position = al_syntax::types::SyntaxPosition {
        line: diag.range.start.line,
        character: diag.range.start.character,
    };
    let mut node = al_syntax::find_node_at_position(&parsed.tree, text, syntax_position)?;
    while !matches!(
        node.kind(),
        "regular_variable_declaration" | "label_declaration"
    ) {
        node = node.parent()?;
    }
    let declaration = node;

    let mut names_cursor = declaration.walk();
    let names: Vec<_> = declaration
        .children_by_field_name("name", &mut names_cursor)
        .collect();
    if names.is_empty() {
        return None;
    }

    let point = tree_sitter::Point {
        row: diag.range.start.line as usize,
        column: text
            .lines()
            .nth(diag.range.start.line as usize)
            .map(|line| {
                al_syntax::utf16_col_to_byte_offset(line, diag.range.start.character as usize)
            })
            .unwrap_or(0),
    };
    let target_index = names
        .iter()
        .position(|name| node_contains_point(*name, point))
        .or_else(|| (names.len() == 1).then_some(0))?;
    let target = names[target_index];
    let name = al_syntax::node_text_clean(target, text.as_bytes())?;

    let independently_unused =
        al_syntax::lint::lint(&parsed.tree, text)
            .into_iter()
            .any(|diagnostic| {
                diagnostic.code == "AL-NL010"
                    && diagnostic.range.start_byte == target.start_byte()
                    && diagnostic.range.end_byte == target.end_byte()
            });
    if !independently_unused {
        return None;
    }

    if names.len() > 1 {
        let range = if let Some(next) = names.get(target_index + 1) {
            tree_sitter::Range {
                start_byte: target.start_byte(),
                end_byte: next.start_byte(),
                start_point: target.start_position(),
                end_point: next.start_position(),
            }
        } else {
            let previous = names.get(target_index.checked_sub(1)?)?;
            tree_sitter::Range {
                start_byte: previous.end_byte(),
                end_byte: target.end_byte(),
                start_point: previous.end_position(),
                end_point: target.end_position(),
            }
        };
        return Some((
            name,
            TextEdit {
                range: al_syntax::ts_range_to_syntax(&range, text.as_bytes()).into(),
                new_text: String::new(),
            },
        ));
    }

    // Removing the sole declaration would also discard an initializer, whose
    // expression may have side effects even when the resulting value is never
    // referenced. Leave that case diagnostic-only.
    if declaration.kind() == "regular_variable_declaration"
        && declaration.child_by_field_name("value").is_some()
    {
        return None;
    }

    let mut container = declaration;
    while let Some(parent) = container.parent() {
        if parent.kind() == "var_section" {
            break;
        }
        container = parent;
    }
    if container.parent().map(|parent| parent.kind()) != Some("var_section") {
        return None;
    }

    Some((
        name,
        TextEdit {
            range: whole_declaration_range(text, container.range()),
            new_text: String::new(),
        },
    ))
}

fn node_contains_point(node: tree_sitter::Node<'_>, point: tree_sitter::Point) -> bool {
    let start = node.start_position();
    let end = node.end_position();
    (point.row > start.row || (point.row == start.row && point.column >= start.column))
        && (point.row < end.row || (point.row == end.row && point.column <= end.column))
}

fn whole_declaration_range(text: &str, range: tree_sitter::Range) -> Range {
    // The tree already carries byte offsets. Splitting the entire file for
    // every removed field makes a card with many fields quadratic.
    let prefix = &text[range.start_byte - range.start_point.column..range.start_byte];
    let suffix = &text[range.end_byte..];
    let tail = suffix.split('\n').next().unwrap_or_default();
    if prefix.trim().is_empty() && tail.trim().is_empty() {
        let end = if tail.len() < suffix.len() {
            Position {
                line: range.end_point.row as u32 + 1,
                character: 0,
            }
        } else {
            al_syntax::ts_range_to_syntax(&range, text.as_bytes())
                .end
                .into()
        };
        return Range {
            start: Position {
                line: range.start_point.row as u32,
                character: 0,
            },
            end,
        };
    }
    al_syntax::ts_range_to_syntax(&range, text.as_bytes()).into()
}

/// Insert an annotation immediately inside the declaration block that starts
/// at `declaration_line`. Quotes and line comments are skipped while locating
/// the opening brace, so names such as `"Value { old }"` cannot redirect the
/// edit. The returned columns are UTF-16 LSP columns.
///
/// The forward search is bounded by *structure*, not by a line budget: it stops
/// at the first unquoted brace. A fixed 16-line window silently dropped the
/// AL-NL002/AL-NL006 quick fixes for declarations whose `{` sits further down
/// (heavily commented field headers, multi-line `field(...)` signatures).
pub(super) fn annotation_edit(
    text: &str,
    declaration_line: u32,
    property: &str,
) -> Option<TextEdit> {
    let lines: Vec<&str> = text.split('\n').collect();
    let declaration = *lines.get(declaration_line as usize)?;
    let declaration_indent = declaration
        .get(..declaration.len() - declaration.trim_start().len())?
        .to_string();

    for (line_index, line) in lines.iter().enumerate().skip(declaration_line as usize) {
        let brace_byte = match unquoted_brace(line) {
            Some((byte, '{')) => byte,
            // A closing brace before any opening one means this declaration has
            // no block of its own — there is nowhere to put the property.
            Some(_) => return None,
            None => continue,
        };
        let after_brace = &line[brace_byte + 1..];
        let leading_whitespace_bytes = after_brace.len() - after_brace.trim_start().len();
        let start_byte = brace_byte + 1;
        let end_byte = start_byte + leading_whitespace_bytes;
        let property_indent = format!("{declaration_indent}    ");
        let next_indent = if after_brace.trim_start().starts_with('}') {
            &declaration_indent
        } else {
            &property_indent
        };
        let new_text = if after_brace.trim().is_empty() {
            format!("\n{property_indent}{property}")
        } else {
            format!("\n{property_indent}{property}\n{next_indent}")
        };
        return Some(TextEdit {
            range: Range {
                start: Position {
                    line: line_index as u32,
                    character: al_syntax::byte_col_to_utf16_col(line, start_byte),
                },
                end: Position {
                    line: line_index as u32,
                    character: al_syntax::byte_col_to_utf16_col(line, end_byte),
                },
            },
            new_text,
        });
    }
    None
}

/// First `{` or `}` on `line` that is not inside a quoted span and not part of
/// a line comment, as `(byte_offset, brace)`.
fn unquoted_brace(line: &str) -> Option<(usize, char)> {
    let mut chars = line.char_indices().peekable();
    let mut single_quoted = false;
    let mut double_quoted = false;
    while let Some((byte, ch)) = chars.next() {
        if !single_quoted
            && !double_quoted
            && ch == '/'
            && chars.peek().is_some_and(|(_, next)| *next == '/')
        {
            return None;
        }
        if ch == '\'' && !double_quoted {
            if single_quoted && chars.peek().is_some_and(|(_, next)| *next == '\'') {
                chars.next();
            } else {
                single_quoted = !single_quoted;
            }
            continue;
        }
        if ch == '"' && !single_quoted {
            if double_quoted && chars.peek().is_some_and(|(_, next)| *next == '"') {
                chars.next();
            } else {
                double_quoted = !double_quoted;
            }
            continue;
        }
        if (ch == '{' || ch == '}') && !single_quoted && !double_quoted {
            return Some((byte, ch));
        }
    }
    None
}

/// Whether code actions are enabled in the workspace config
/// (`enableCodeActions`, default true). Checked at the query level so the
/// LSP and daemon transports both honor the setting.
fn code_actions_enabled(workspace: &Workspace) -> bool {
    // `config` is a tokio RwLock and this query is sync — try_read and fail
    // OPEN on contention (a briefly-contended lock must not hide actions).
    workspace
        .config
        .try_read()
        .map(|c| c.enable_code_actions)
        .unwrap_or(true)
}

/// A decoded string can contain actual double quotes at both ends.
fn quote_identifier_value(name: &str) -> String {
    let is_bare = !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !al_syntax::language_data::is_keyword(name);
    if is_bare {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

fn detect_indent(text: &str, line: u32) -> String {
    if let Some(line_str) = text.lines().nth(line as usize) {
        let indent_len = line_str.len() - line_str.trim_start().len();
        line_str[..indent_len].to_string()
    } else {
        "    ".to_string()
    }
}

mod action_ref;
mod add_parens;
mod doc_region;
mod events;
mod if_to_case;
mod implement_interface;
mod make_local;
pub(in crate::queries) use make_local::contains_identifier_ignore_ascii_case;
mod application_area;
mod namespace;
mod report_layout;
mod sections;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests_hook;
mod tooltip;
mod with_elimination;

#[cfg(test)]
mod tests {
    use super::*;
    use al_workspace::Workspace;

    fn unused_diagnostic(source: &str, name_text: &str) -> DiagnosticInfo {
        let parsed = al_syntax::AlParser::parse_quick(source);
        let diagnostic = al_syntax::lint::lint(&parsed.tree, source)
            .into_iter()
            .find(|diagnostic| {
                diagnostic.code == "AL-NL010"
                    && &source[diagnostic.range.start_byte..diagnostic.range.end_byte] == name_text
            })
            .unwrap_or_else(|| panic!("missing AL-NL010 for {name_text}"));
        DiagnosticInfo {
            range: al_syntax::ts_range_to_syntax(&diagnostic.range, source.as_bytes()).into(),
            message: diagnostic.message,
            code: Some(diagnostic.code),
        }
    }

    /// Fixture recorded with alc 18.1.43: journey project, `JourneyItem.Init();`
    /// changed to `JourneyItem.Init()`. alc reported AL0111 at 8:9 to 8:20 (1 based).
    const ALC_AL0111_ERRORLOG: &str =
        include_str!("../../../../al-syntax/tests/fixtures/alc/semi.errorlog.json");
    const ALC_AL0111_SOURCE: &str =
        include_str!("../../../../al-syntax/tests/fixtures/alc/semi.al");

    fn alc_al0111_diagnostic() -> DiagnosticInfo {
        let log: serde_json::Value = serde_json::from_str(ALC_AL0111_ERRORLOG).unwrap();
        let issue = &log["issues"][0];
        let region = &issue["locations"][0]["analysisTarget"][0]["region"];
        let n = |key: &str| region[key].as_u64().unwrap() as u32 - 1;
        DiagnosticInfo {
            range: Range {
                start: Position {
                    line: n("startLine"),
                    character: n("startColumn"),
                },
                end: Position {
                    line: n("endLine"),
                    character: n("endColumn"),
                },
            },
            message: issue["fullMessage"].as_str().unwrap().to_string(),
            code: Some(issue["ruleId"].as_str().unwrap().to_string()),
        }
    }

    #[test]
    fn missing_semicolon_quick_fix_uses_the_recorded_alc_range() {
        let diag = alc_al0111_diagnostic();
        assert_eq!(diag.code.as_deref(), Some("AL0111"));
        let edit = missing_semicolon_edit(ALC_AL0111_SOURCE, &[], &diag).expect("edit");
        assert_eq!(edit.new_text, ";");
        // End of `JourneyItem.Init()` on line 7 (0 based 6), after the `)`.
        assert_eq!(
            edit.range.start,
            Position {
                line: 6,
                character: 26
            }
        );
        assert_eq!(edit.range.start, edit.range.end);
        let fixed = apply_edit(ALC_AL0111_SOURCE, &edit);
        assert!(fixed.contains("        JourneyItem.Init();\n"));
        assert!(al_syntax::AlParser::parse_quick(&fixed).errors.is_empty());
    }

    #[test]
    fn missing_semicolon_quick_fix_refuses_a_range_that_is_not_the_error() {
        let mut diag = alc_al0111_diagnostic();
        diag.range.start.line = 2;
        assert!(missing_semicolon_edit(ALC_AL0111_SOURCE, &[], &diag).is_none());
    }

    fn apply_edit(source: &str, edit: &TextEdit) -> String {
        fn offset(source: &str, position: Position) -> usize {
            let mut line_start = 0usize;
            for _ in 0..position.line {
                line_start += source[line_start..]
                    .find('\n')
                    .map(|relative| relative + 1)
                    .expect("edit line exists");
            }
            let line_end = source[line_start..]
                .find('\n')
                .map_or(source.len(), |relative| line_start + relative);
            let line = &source[line_start..line_end];
            line_start + al_syntax::utf16_col_to_byte_offset(line, position.character as usize)
        }
        let start = offset(source, edit.range.start);
        let end = offset(source, edit.range.end);
        format!("{}{}{}", &source[..start], edit.new_text, &source[end..])
    }

    /// `enableCodeActions` was parsed from user settings but never
    /// consumed — setting it to false had no effect. The query (the common
    /// choke point for both the LSP and daemon transports) must honor it.
    #[test]
    fn source_actions_respect_enable_code_actions_toggle() {
        let ws = Workspace::new();
        let uri = url::Url::parse("file:///proj/src/X.al").unwrap();
        let source =
            "codeunit 50100 \"Hello World\"\n{\n    procedure Greet()\n    begin\n    end;\n}\n";
        ws.documents.open(uri.clone(), source.to_string()).unwrap();
        let range = Range {
            start: crate::queries::Position {
                line: 2,
                character: 14,
            },
            end: crate::queries::Position {
                line: 2,
                character: 14,
            },
        };

        let enabled = source_actions(&ws, &uri, range);
        assert!(
            !enabled.is_empty(),
            "expected at least one source action with code actions enabled"
        );

        {
            let mut cfg = ws.config.try_write().expect("config lock");
            cfg.enable_code_actions = false;
        }
        let disabled = source_actions(&ws, &uri, range);
        assert!(
            disabled.is_empty(),
            "enableCodeActions=false must suppress source actions; got {} action(s)",
            disabled.len()
        );
    }

    #[test]
    fn lint_annotation_quick_fixes_emit_real_utf16_edits() {
        let ws = Workspace::new();
        let uri = url::Url::parse("file:///proj/src/X.al").unwrap();
        let source = "table 50100 \"Value { old }\"\n{\n    fields\n    {\n        field(1; Name; Text[20])\n        {\n        }\n    }\n}\n";
        let diagnostic = DiagnosticInfo {
            range: Range {
                start: Position {
                    line: 4,
                    character: 0,
                },
                end: Position {
                    line: 4,
                    character: 0,
                },
            },
            message: "Table field has no DataClassification property.".to_string(),
            code: Some("AL-NL002".to_string()),
        };

        let action = quick_fix_for_diagnostic(&ws, &uri, source, &diagnostic)
            .expect("registered lint rule must provide a fix");
        let edit = &action.edit.expect("workspace edit").changes[0].1[0];
        assert_eq!(edit.range.start.line, 5);
        assert_eq!(edit.range.start.character, 9);
        assert_eq!(
            edit.new_text,
            "\n            DataClassification = CustomerContent;"
        );
    }

    #[test]
    fn lint_quick_fixes_respect_enable_code_actions_toggle() {
        let ws = Workspace::new();
        ws.config.try_write().unwrap().enable_code_actions = false;
        let uri = url::Url::parse("file:///proj/src/X.al").unwrap();
        let diagnostic = DiagnosticInfo {
            range: Range::default(),
            message: "missing".to_string(),
            code: Some("AL-NL006".to_string()),
        };
        assert!(quick_fix_for_diagnostic(&ws, &uri, "page 50100 X { }", &diagnostic).is_none());
    }

    #[test]
    fn unused_local_quick_fix_removes_single_declaration_and_attributes() {
        let ws = Workspace::new();
        let uri = url::Url::parse("file:///proj/src/X.al").unwrap();
        let source = r#"codeunit 50100 X
{
    procedure Exercise()
    var
        [NonDebuggable]
        Unused: Integer;
        Used: Integer;
    begin
        Used := 1;
    end;
}"#;
        let diagnostic = unused_diagnostic(source, "Unused");
        let action = quick_fix_for_diagnostic(&ws, &uri, source, &diagnostic)
            .expect("unused local must have a removal");
        assert_eq!(action.title, "Remove unused variable 'Unused'");
        let edit = &action.edit.expect("workspace edit").changes[0].1[0];
        assert_eq!(
            edit.range.start,
            Position {
                line: 4,
                character: 0
            }
        );
        assert_eq!(
            edit.range.end,
            Position {
                line: 6,
                character: 0
            }
        );
        let updated = apply_edit(source, edit);
        assert!(!updated.contains("NonDebuggable"));
        assert!(!updated.contains("Unused"));
        assert!(updated.contains("Used: Integer;"));
        assert!(!al_syntax::AlParser::parse_quick(&updated)
            .tree
            .root_node()
            .has_error());
    }

    #[test]
    fn unused_local_quick_fix_removes_one_name_from_multi_name_declaration() {
        let ws = Workspace::new();
        let uri = url::Url::parse("file:///proj/src/X.al").unwrap();
        let source = r#"codeunit 50100 X
{
    procedure Exercise()
    var
        FirstUnused, Used, LastUnused: Integer;
    begin
        Used := 1;
    end;
}"#;

        let first =
            quick_fix_for_diagnostic(&ws, &uri, source, &unused_diagnostic(source, "FirstUnused"))
                .expect("first unused name removal");
        let first_edit = &first.edit.expect("workspace edit").changes[0].1[0];
        let without_first = apply_edit(source, first_edit);
        assert!(without_first.contains("Used, LastUnused: Integer;"));

        let last =
            quick_fix_for_diagnostic(&ws, &uri, source, &unused_diagnostic(source, "LastUnused"))
                .expect("last unused name removal");
        let last_edit = &last.edit.expect("workspace edit").changes[0].1[0];
        let without_last = apply_edit(source, last_edit);
        assert!(without_last.contains("FirstUnused, Used: Integer;"));
    }

    #[test]
    fn unused_local_quick_fix_refuses_used_or_side_effecting_declarations() {
        let ws = Workspace::new();
        let uri = url::Url::parse("file:///proj/src/X.al").unwrap();
        let source = r#"codeunit 50100 X
{
    procedure Compute(): Integer
    begin
        exit(1);
    end;

    procedure Exercise()
    var
        Used: Integer;
        Initialized: Integer := Compute();
    begin
        Used := 1;
    end;
}"#;

        let used = DiagnosticInfo {
            range: Range {
                start: Position {
                    line: 9,
                    character: 8,
                },
                end: Position {
                    line: 9,
                    character: 12,
                },
            },
            message: "spoofed unused diagnostic".to_string(),
            code: Some("AL-NL010".to_string()),
        };
        assert!(quick_fix_for_diagnostic(&ws, &uri, source, &used).is_none());

        let initialized = unused_diagnostic(source, "Initialized");
        assert!(
            quick_fix_for_diagnostic(&ws, &uri, source, &initialized).is_none(),
            "removing an initializer could discard side effects"
        );
    }

    #[test]
    fn historical_unused_local_code_uses_the_same_proven_safe_fix() {
        let ws = Workspace::new();
        let uri = url::Url::parse("file:///proj/src/X.al").unwrap();
        let source = r#"codeunit 50100 X
{
    procedure Exercise()
    var
        Unused: Integer;
    begin
    end;
}"#;
        let mut diagnostic = unused_diagnostic(source, "Unused");
        diagnostic.code = Some("AL-L005".to_string());
        assert!(quick_fix_for_diagnostic(&ws, &uri, source, &diagnostic).is_some());
    }

    #[test]
    fn unsafe_lint_rules_do_not_receive_guessed_edits() {
        let ws = Workspace::new();
        let uri = url::Url::parse("file:///proj/src/X.al").unwrap();
        for code in ["AL-NL001", "AL-NL005", "AL-NL007"] {
            let diagnostic = DiagnosticInfo {
                range: Range::default(),
                message: "manual decision required".to_string(),
                code: Some(code.to_string()),
            };
            assert!(
                quick_fix_for_diagnostic(&ws, &uri, "codeunit 50100 X { }", &diagnostic).is_none(),
                "{code} must stay diagnostic-only"
            );
        }
    }

    #[test]
    fn code_action_kind_serializes_to_lsp_string() {
        assert_eq!(
            serde_json::to_value(CodeActionKind::QuickFix).unwrap(),
            "quickfix"
        );
        assert_eq!(
            serde_json::to_value(CodeActionKind::Refactor).unwrap(),
            "refactor"
        );
        assert_eq!(
            serde_json::to_value(CodeActionKind::Source).unwrap(),
            "source"
        );
    }

    fn open_doc(ws: &al_workspace::Workspace, uri: &Url, al_code: &str) {
        ws.documents.open(uri.clone(), al_code.to_string()).unwrap();
    }

    #[test]
    fn application_area_requires_a_valid_selection_in_one_object() {
        let page = concat!(
            "    page 50100 Fixture\r\n",
            "    {\r\n",
            "    /* 📦 */ layout { area(Content) { field(A; A) { ApplicationArea = All; } } }\r\n",
            "    }  ",
        );
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/Select.al").unwrap();
        let pos = |(line, character)| Position { line, character };
        let offered = |a, b| {
            let range = Range {
                start: pos(a),
                end: pos(b),
            };
            source_actions_filtered(&ws, &uri, range, |k| k == CodeActionKind::Refactor)
                .into_iter()
                .any(|a| a.title.starts_with("Set ApplicationArea"))
        };

        open_doc(&ws, &uri, &format!("{page}\r\npage 50101 Other {{ }}\r\n"));
        for (start, end, expected) in [
            ((2, 15), (2, 15), true),
            ((2, 7), (2, 9), true), // both sides of the emoji
            ((0, 0), (3, 5), true),
            ((0, 0), (3, 7), true),
            ((0, 0), (4, 0), true), // exclusive end at next object
            ((2, 8), (2, 8), false),
            ((2, 8), (2, 15), false),
            ((2, 1), (2, 8), false),
            ((2, 999), (2, 999), false),
            ((2, 5), (2, 999), false),
            ((2, 5), (999, 0), false),
            ((2, 15), (2, 4), false),
            ((3, 1), (2, 12), false),
            ((0, 0), (4, 1), false),
            ((2, 15), (4, 10), false),
        ] {
            assert_eq!(offered(start, end), expected, "{start:?}..{end:?}");
        }

        open_doc(&ws, &uri, &format!("{page}page 50101 Other {{ }}\r\n"));
        assert!(!offered((0, 0), (3, 9)));
        assert!(!offered((0, 0), (4, 0)));
        open_doc(&ws, &uri, &format!("{page}\r\n"));
        assert!(offered((0, 0), (4, 0)));
        open_doc(&ws, &uri, page);
        assert!(!offered((0, 0), (4, 0)));
    }

    #[test]
    fn source_actions_handles_malformed_ranges_without_panic() {
        let ws = Workspace::new();
        let al_code = r#"codeunit 50100 "Test"
{
    procedure DoIt(x: Integer)
    begin
        if x = 1 then
            Message('one');
    end;
}
"#;
        let uri = Url::parse("file:///test/Malformed.al").unwrap();
        open_doc(&ws, &uri, al_code);
        let total = al_code.lines().count() as u32;

        let cases = [
            // end line at the u32 boundary
            (0u32, u32::MAX),
            // start well past the document
            (total + 100, total + 100),
            // backwards range (end < start)
            (5, 1),
        ];

        for (start_line, end_line) in cases {
            let range = Range {
                start: super::super::Position {
                    line: start_line,
                    character: 0,
                },
                end: super::super::Position {
                    line: end_line,
                    character: 0,
                },
            };
            // The contract is simply: no panic. Return value may be empty or not.
            let _ = source_actions(&ws, &uri, range);
        }
    }

    /// A `quickfix` only request ran Make Local, which scans every indexed
    /// file, and then dropped its `Refactor` result.
    #[test]
    fn source_actions_filtered_skips_refactor_producers_for_a_quick_fix_request() {
        let ws = Workspace::new();
        let al_code = r#"codeunit 50100 "My Codeunit"
{
    procedure UniqueFilteredHelper()
    begin
        Message('helper');
    end;
}
"#;
        let uri = Url::parse("file:///test/FilteredMakeLocal.al").unwrap();
        open_doc(&ws, &uri, al_code);
        let at = Position {
            line: 2,
            character: 4,
        };
        let range = Range { start: at, end: at };

        let all = source_actions(&ws, &uri, range);
        assert!(
            all.iter()
                .any(|a| a.kind == CodeActionKind::Refactor && a.title == "Make procedure local"),
            "source_actions offers Make Local: {all:?}"
        );

        let quick_fixes =
            source_actions_filtered(&ws, &uri, range, |kind| kind == CodeActionKind::QuickFix);
        assert!(
            quick_fixes
                .iter()
                .all(|a| a.kind != CodeActionKind::Refactor),
            "{quick_fixes:?}"
        );
    }
}
