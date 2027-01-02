//! Query implementations for AL language features.
//!
//! Each query takes `&Workspace` and returns transport-agnostic types.
//! al-lsp converts results to LSP types at the boundary.

pub mod arch_lint;
mod argument_completions;
pub mod audit;
pub(crate) mod binding;
pub mod breaking_changes;
pub mod bulk_fix;
pub(crate) mod call_context;
pub mod code_actions;
pub mod code_lens;
pub mod completions;
pub mod complexity;
#[cfg(test)]
mod dangling_extension_tests;
pub mod dead_code;
#[cfg(test)]
mod deep_nesting_tests;
pub mod definition;
pub mod deps;
pub mod diagnostics;
pub mod duplicates;
pub mod events;
pub mod folding;
pub mod format;
pub mod free_ids;
pub mod hover;
pub mod impact;
pub mod implementation;
pub mod inlay_hints;
pub mod native_check;
pub(crate) mod native_facts;
pub mod obsolescence;
pub mod obsolete_usage;
pub mod package_diff;
pub mod pass_rows;
pub mod profiler_hints;
mod property_completions;
#[cfg(test)]
mod property_completions_tests;
#[cfg(test)]
mod property_sweep_tests;
mod receivers;
pub mod references;
pub mod rename;
pub mod search;
pub mod semantic_tokens;
pub mod signature;
pub mod source;
pub mod sql_patterns;
pub mod suggest_event;
pub mod symbols;
pub mod test_coverage;
pub mod test_diagnostics;
pub mod tests;
pub mod transaction_lint;
pub mod upgrade;

use al_symbols::SymbolEntry;
use al_syntax::IdentifierText;
use url::Url;

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceQueryError {
    #[error("whole-workspace query refused an incomplete source snapshot: {reason}")]
    IncompleteSourceSnapshot { reason: String },
    /// The request was cancelled before the query finished.
    #[error("whole-workspace query was cancelled")]
    Cancelled,
}

impl From<crate::workspace_sources::WorkspaceSourceError> for WorkspaceQueryError {
    fn from(error: crate::workspace_sources::WorkspaceSourceError) -> Self {
        Self::IncompleteSourceSnapshot {
            reason: error.to_string(),
        }
    }
}

/// Extract the clean (unquoted) name from a tree-sitter node.
///
/// Returns `None` when the node's text is invalid UTF-8 or empty after stripping
/// the surrounding double-quotes. Callers typically early-return on `None` — this
/// bundles the three-line pattern repeated across hover, definition, references,
/// rename, and implementation.
///
/// Delegates to `al_syntax::node_text_clean`, so a name that escapes an embedded
/// quote by doubling it (`"Cust ""Main"" Rec"`) yields the same key the syntax
/// layer stores it under. Unescaping allocates, hence the owned `String`.
pub fn node_clean_name(node: tree_sitter::Node<'_>, source: &[u8]) -> Option<String> {
    al_syntax::node_text_clean(node, source)
}

/// Signature help and completions must read the same declarations. An
/// unsaved editor snapshot can be ahead of the last file index publication.
pub(crate) fn source_symbols(
    workspace: &al_workspace::Workspace,
    uri: &url::Url,
    tree: &tree_sitter::Tree,
    text: &str,
) -> std::sync::Arc<Vec<al_syntax::SyntaxDocumentSymbol>> {
    let cached = uri.to_file_path().ok().and_then(|path| {
        let source = workspace.file_index.cached_parse_entry(&path)?;
        if source.0.as_str() != text {
            return None;
        }
        workspace.file_index.cached_symbol_entry(&path)
    });
    cached.unwrap_or_else(|| std::sync::Arc::new(al_syntax::extract_document_symbols(tree, text)))
}

fn local_procedures(
    symbols: &[al_syntax::SyntaxDocumentSymbol],
    position: Position,
) -> impl Iterator<Item = &al_syntax::SyntaxDocumentSymbol> {
    let cursor = (position.line, position.character);
    symbols
        .iter()
        .filter(move |object| {
            let start = object.range.start;
            let end = object.range.end;
            (start.line, start.character) <= cursor && cursor <= (end.line, end.character)
        })
        .flat_map(|object| object.children.iter().flatten())
        .filter(|child| is_procedure_symbol(child.kind.into()))
}

/// The syntax binder remains authoritative. This matcher just excludes
/// files that cannot contain a caller, subscriber or reference.
struct IdentifierFilter {
    names: Vec<String>,
    matcher: aho_corasick::AhoCorasick,
}

impl IdentifierFilter {
    fn is_match(&self, text: &[u8]) -> bool {
        self.matcher.is_match(text)
    }

    fn matches_names(&self, names: &[&str]) -> bool {
        self.names.len() == names.len()
            && self
                .names
                .iter()
                .zip(names)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
    }
}

fn identifier_prefilter(
    workspace: &al_workspace::Workspace,
    name: &str,
) -> Option<std::sync::Arc<IdentifierFilter>> {
    identifier_set_prefilter(workspace, &[name])
}

/// A regex alternation of long procedure names can hit its size limit;
/// truncating them to prefixes admits most of a project for `OnBefore`
/// and `OnAfter`. Aho-Corasick searches for the complete literals together.
/// Leave Unicode, escaped names and unusually large sets to the binder.
fn identifier_matcher(names: &[&str]) -> Option<aho_corasick::AhoCorasick> {
    const MAX_NAME_BYTES: usize = 128 * 1024;
    let mut remaining = MAX_NAME_BYTES;
    if names.is_empty() {
        return None;
    }
    for name in names {
        if name.is_empty() || !name.is_ascii() || name.contains(['"', '\'']) {
            return None;
        }
        remaining = remaining.checked_sub(name.len())?;
    }
    aho_corasick::AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build(names)
        .ok()
}

fn identifier_set_prefilter(
    workspace: &al_workspace::Workspace,
    names: &[&str],
) -> Option<std::sync::Arc<IdentifierFilter>> {
    // Keep just one matcher per workspace, with no file hits or misses
    // to invalidate. Construct it outside the lock on a cache miss.
    let cache = diagnostics::native_pass_cache(workspace);
    let last = || {
        cache
            .identifier_filter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    if let Some(previous) = last().as_ref().filter(|filter| filter.matches_names(names)) {
        return Some(std::sync::Arc::clone(previous));
    }
    let matcher = identifier_matcher(names)?;
    let filter = std::sync::Arc::new(IdentifierFilter {
        names: names.iter().map(|s| (*s).to_owned()).collect(),
        matcher,
    });
    *last() = Some(std::sync::Arc::clone(&filter));
    Some(filter)
}

/// Parse a procedure detail string such as `"(var SalesHeader: Record; Preview: Boolean): Boolean"`
/// into a list of `(raw_label, name, type_string)` triples using paren-depth-aware splitting.
///
/// - `raw_label` is the trimmed parameter text as it appears in the detail string (e.g.
///   `"var SalesHeader: Record"`).  Callers that show the parameter in UI (e.g. signature help)
///   should use this field so that the `var` modifier is preserved.
/// - `name` is the identifier with the `var` prefix and surrounding quotes stripped.
/// - `type_string` is the text after `:`, trimmed.  Empty string when there is no `:`.
/// - Returns an empty `Vec` when the detail string has no opening parenthesis or empty params.
///
/// All callers that need only names, only types, or full parameter labels should derive their
/// needed shapes from this single function rather than re-implementing the parsing logic.
pub fn parse_detail_params(detail: &str) -> Vec<(String, String, String)> {
    let mut parameters = Vec::new();
    let tail = al_syntax::context::scan_signature(detail, |raw, name, ty| {
        let name = name
            .split_once(char::is_whitespace)
            .filter(|(modifier, _)| modifier.eq_ignore_ascii_case("var"))
            .map_or(name, |(_, name)| name.trim_start())
            .unquote_identifier();
        if !name.is_empty() {
            parameters.push((raw.to_owned(), name.into_owned(), ty.to_owned()));
        }
    });
    if tail.is_none() {
        return Vec::new();
    }
    parameters
}

/// Create (or look up) the virtual AL file for a symbol index entry and return
/// its URI and the range of `member_name` within it (or a default range when
/// `member_name` is `None` or the member cannot be located).
///
/// Shared by definition, implementation, and any other query that needs to
/// navigate into a symbol from a `.app` package.
/// The extracted source file for `entry`, without locating a range inside it.
///
/// [`get_or_create_virtual_file`] reads the whole extracted source back to find
/// the object's declaration line. A caller that only wants the file itself
/// skips that read, which for a base-app object is several thousand lines.
pub fn virtual_file_path(
    workspace: &al_workspace::Workspace,
    entry: &SymbolEntry,
) -> Option<std::path::PathBuf> {
    let app_path = workspace.symbols.app_path_for_entry(entry);
    al_symbols::virtual_file::get_or_create(entry, app_path.as_deref()).ok()
}

pub fn get_or_create_virtual_file(
    workspace: &al_workspace::Workspace,
    entry: &SymbolEntry,
    member_name: Option<&str>,
) -> Option<(Url, Range)> {
    let app_path = workspace.symbols.app_path_for_entry(entry);
    match al_symbols::virtual_file::get_or_create(entry, app_path.as_deref()) {
        Ok(path) => {
            let uri = match Url::from_file_path(&path) {
                Ok(uri) => uri,
                Err(()) => {
                    tracing::warn!(path = %path.display(), "virtual-file path is not absolute");
                    return None;
                }
            };
            workspace
                .symbols
                .remember_virtual_owner(uri.as_str(), entry);
            // Prefer the requested member, then the object's declaration.
            let member_range = member_name.and_then(|name| {
                al_symbols::virtual_file::find_member_range(
                    &path,
                    name,
                    al_symbols::virtual_file::MemberKind::Unknown,
                )
            });
            let range = member_range
                .or_else(|| al_symbols::virtual_file::find_object_range(&path, entry))
                .map(|r| Range {
                    start: Position {
                        line: r.line,
                        character: r.col_start,
                    },
                    end: Position {
                        line: r.line,
                        character: r.col_end,
                    },
                })
                .unwrap_or_default();
            Some((uri, range))
        }
        Err(e) => {
            tracing::debug!(
                package = %entry.package,
                kind = ?entry.kind,
                name = %entry.name,
                error = %e,
                "queries::get_or_create_virtual_file: virtual_file::get_or_create failed; \
                 returning None to caller"
            );
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AlSymbolKind {
    File,
    Module,
    Namespace,
    Class,
    Method,
    Property,
    Field,
    Constructor,
    Enum,
    EnumMember,
    Interface,
    Function,
    Variable,
    Constant,
    String,
    Number,
    Boolean,
    Array,
    Object,
    Struct,
    Event,
    Operator,
    TypeParameter,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlDocumentSymbol {
    pub name: std::string::String,
    pub detail: Option<std::string::String>,
    pub kind: AlSymbolKind,
    pub range: Range,
    pub selection_range: Range,
    pub children: Option<Vec<AlDocumentSymbol>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlFoldingRangeKind {
    Comment,
    Imports,
    Region,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlFoldingRange {
    pub start_line: u32,
    pub start_character: Option<u32>,
    pub end_line: u32,
    pub end_character: Option<u32>,
    pub kind: Option<AlFoldingRangeKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AlInlayHintKind {
    Type,
    Parameter,
}

/// Serialised as the bare string, as LSP writes a string label.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum AlInlayHintLabel {
    String(std::string::String),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlInlayHint {
    pub position: Position,
    pub label: AlInlayHintLabel,
    pub kind: Option<AlInlayHintKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub padding_left: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub padding_right: Option<bool>,
}

pub fn is_procedure_symbol(kind: AlSymbolKind) -> bool {
    kind == AlSymbolKind::Function || kind == AlSymbolKind::Event
}

pub(crate) fn scope_label(scope: &al_syntax::type_resolver::VariableScope) -> &'static str {
    match scope {
        al_syntax::type_resolver::VariableScope::Local => "local variable",
        al_syntax::type_resolver::VariableScope::Parameter => "parameter",
        al_syntax::type_resolver::VariableScope::ReturnValue => "return value",
        al_syntax::type_resolver::VariableScope::Global => "global variable",
        al_syntax::type_resolver::VariableScope::SelfImplicit => "self",
        al_syntax::type_resolver::VariableScope::TriggerImplicit => "trigger variable",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct Position {
    pub line: u32,
    pub character: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct Range {
    pub start: Position,
    pub end: Position,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Location {
    pub uri: Url,
    pub range: Range,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TextEdit {
    pub range: Range,
    #[serde(rename = "newText")]
    pub new_text: String,
}

#[derive(Debug, Clone, Default)]
pub struct WorkspaceEdit {
    pub changes: Vec<(Url, Vec<TextEdit>)>,
}

impl serde::Serialize for WorkspaceEdit {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(1))?;
        let changes_map: std::collections::HashMap<&str, &Vec<TextEdit>> = self
            .changes
            .iter()
            .map(|(uri, edits)| (uri.as_str(), edits))
            .collect();
        map.serialize_entry("changes", &changes_map)?;
        map.end()
    }
}

impl From<al_syntax::types::SyntaxPosition> for Position {
    fn from(p: al_syntax::types::SyntaxPosition) -> Self {
        Self {
            line: p.line,
            character: p.character,
        }
    }
}

impl From<Position> for al_syntax::types::SyntaxPosition {
    fn from(p: Position) -> Self {
        Self {
            line: p.line,
            character: p.character,
        }
    }
}

impl From<al_syntax::types::SyntaxRange> for Range {
    fn from(r: al_syntax::types::SyntaxRange) -> Self {
        Self {
            start: r.start.into(),
            end: r.end.into(),
        }
    }
}

impl From<Range> for al_syntax::types::SyntaxRange {
    fn from(r: Range) -> Self {
        Self {
            start: r.start.into(),
            end: r.end.into(),
        }
    }
}

#[cfg(test)]
mod load_tests;

#[cfg(test)]
#[allow(clippy::items_after_test_module)] // From<Syntax*> impls follow (relocated in extraction)
mod query_types_tests {
    use super::*;

    /// The daemon's wire shape is LSP's: camelCase keys and a string label,
    /// not the Rust field names and enum tagging.
    #[test]
    fn hints_folding_and_symbols_serialise_as_lsp_does() {
        let hint = AlInlayHint {
            position: Position {
                line: 1,
                character: 2,
            },
            label: AlInlayHintLabel::String("Cust:".into()),
            kind: Some(AlInlayHintKind::Parameter),
            padding_left: None,
            padding_right: Some(true),
        };
        assert_eq!(
            serde_json::to_value(&hint).unwrap(),
            serde_json::json!({
                "position": {"line": 1, "character": 2},
                "label": "Cust:",
                "kind": "Parameter",
                "paddingRight": true,
            })
        );
        let folding = AlFoldingRange {
            start_line: 1,
            start_character: None,
            end_line: 4,
            end_character: None,
            kind: Some(AlFoldingRangeKind::Region),
        };
        let folding = serde_json::to_value(&folding).unwrap();
        assert_eq!(folding["startLine"], 1);
        assert_eq!(folding["kind"], "region");
        let range = Range {
            start: Position {
                line: 0,
                character: 0,
            },
            end: Position {
                line: 0,
                character: 1,
            },
        };
        let symbol = AlDocumentSymbol {
            name: "X".into(),
            detail: None,
            kind: AlSymbolKind::Class,
            range,
            selection_range: range,
            children: None,
        };
        assert!(serde_json::to_value(&symbol).unwrap()["selectionRange"].is_object());
    }

    #[test]
    fn workspace_edit_serializes_to_lsp_map_format() {
        let edit = WorkspaceEdit {
            changes: vec![(
                url::Url::parse("file:///test.al").unwrap(),
                vec![TextEdit {
                    range: Range {
                        start: Position {
                            line: 0,
                            character: 5,
                        },
                        end: Position {
                            line: 0,
                            character: 10,
                        },
                    },
                    new_text: "replaced".to_string(),
                }],
            )],
        };
        let v = serde_json::to_value(&edit).unwrap();
        assert!(v["changes"].is_object(), "changes must be a map");
        let file_edits = &v["changes"]["file:///test.al"];
        assert!(file_edits.is_array(), "URI value must be an array of edits");
        assert_eq!(file_edits[0]["newText"], "replaced");
        assert_eq!(file_edits[0]["range"]["start"]["line"], 0);
    }

    #[test]
    fn workspace_edit_empty_changes() {
        let edit = WorkspaceEdit { changes: vec![] };
        let v = serde_json::to_value(&edit).unwrap();
        assert!(v["changes"].is_object());
        assert_eq!(v["changes"].as_object().unwrap().len(), 0);
    }

    fn first_node_with_text<'a>(
        tree: &'a tree_sitter::Tree,
        source: &[u8],
        target: &str,
    ) -> tree_sitter::Node<'a> {
        let mut cursor = tree.walk();
        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            if node.utf8_text(source).map(|t| t == target).unwrap_or(false) {
                return node;
            }
            stack.extend(node.named_children(&mut cursor));
        }
        panic!("no node with text {target:?} found");
    }

    #[test]
    fn node_clean_name_strips_surrounding_quotes() {
        let source = "codeunit 50000 \"My Codeunit\"\n{\n}\n";
        let mut parser = al_syntax::AlParser::new();
        let result = parser.parse(source);
        let bytes = source.as_bytes();
        let node = first_node_with_text(&result.tree, bytes, "\"My Codeunit\"");
        assert_eq!(node_clean_name(node, bytes).as_deref(), Some("My Codeunit"));
    }

    /// AL doubles an embedded `"` inside a quoted identifier. The lookup key
    /// has to match the name the syntax layer stores, which is the unescaped
    /// one, or hover, definition and rename all miss the declaration.
    #[test]
    fn node_clean_name_unescapes_doubled_quotes() {
        let source = "codeunit 50000 \"My \"\"Big\"\" Codeunit\"\n{\n}\n";
        let mut parser = al_syntax::AlParser::new();
        let result = parser.parse(source);
        let bytes = source.as_bytes();
        let node = first_node_with_text(&result.tree, bytes, "\"My \"\"Big\"\" Codeunit\"");
        assert_eq!(
            node_clean_name(node, bytes).as_deref(),
            Some(r#"My "Big" Codeunit"#)
        );
    }

    #[test]
    fn node_clean_name_unquoted_identifier_passthrough() {
        let source = "codeunit 50000 MyCodeunit\n{\n}\n";
        let mut parser = al_syntax::AlParser::new();
        let result = parser.parse(source);
        let bytes = source.as_bytes();
        let node = first_node_with_text(&result.tree, bytes, "MyCodeunit");
        assert_eq!(node_clean_name(node, bytes).as_deref(), Some("MyCodeunit"));
    }

    #[test]
    fn node_clean_name_returns_none_for_empty_after_strip() {
        let source = "codeunit 50000 \"\"\n{\n}\n";
        let mut parser = al_syntax::AlParser::new();
        let result = parser.parse(source);
        let bytes = source.as_bytes();
        let node = first_node_with_text(&result.tree, bytes, "\"\"");
        assert_eq!(node_clean_name(node, bytes), None);
    }

    #[test]
    fn node_clean_name_invalid_utf8_returns_none() {
        let source = "codeunit 50000 MyCodeunit\n{\n}\n";
        let mut parser = al_syntax::AlParser::new();
        let result = parser.parse(source);
        let mut bad = source.as_bytes().to_vec();
        let idx = source.find("MyCodeunit").unwrap();
        bad[idx] = 0xFF;
        let node = first_node_with_text(&result.tree, source.as_bytes(), "MyCodeunit");
        assert_eq!(node_clean_name(node, &bad), None);
    }

    #[test]
    fn parse_detail_params_basic_named_typed() {
        let params = parse_detail_params("(var SalesHeader: Record; Preview: Boolean): Boolean");
        assert_eq!(params.len(), 2);
        assert_eq!(params[0].0, "var SalesHeader: Record");
        assert_eq!(params[0].1, "SalesHeader");
        assert_eq!(params[0].2, "Record");
        assert_eq!(params[1].0, "Preview: Boolean");
        assert_eq!(params[1].1, "Preview");
        assert_eq!(params[1].2, "Boolean");
    }

    #[test]
    fn parse_detail_params_no_paren_returns_empty() {
        assert!(parse_detail_params("no parens here").is_empty());
        assert!(parse_detail_params("").is_empty());
    }

    #[test]
    fn parse_detail_params_empty_params_returns_empty() {
        assert!(parse_detail_params("(): Boolean").is_empty());
        assert!(parse_detail_params("(   )").is_empty());
    }

    #[test]
    fn parse_detail_params_ignores_delimiters_in_quoted_names() {
        let params = parse_detail_params(
            r#"Check(VAR "Item: A;)": Record "Note "";("; Enabled: Boolean): Record "Report (LCY)""#,
        );
        assert_eq!(params.len(), 2);
        assert_eq!(params[0].1, "Item: A;)");
        assert_eq!(params[0].2, r#"Record "Note "";(""#);
        assert_eq!(params[1].1, "Enabled");
        assert_eq!(params[1].2, "Boolean");
        assert!(parse_detail_params("(A: Integer; B: Integer").is_empty());
    }

    #[test]
    fn parse_detail_params_quoted_name_stripped() {
        let params = parse_detail_params("(\"My Param\": Integer)");
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].1, "My Param");
        assert_eq!(params[0].2, "Integer");
    }

    #[test]
    fn parse_detail_params_param_without_colon_has_empty_type() {
        let params = parse_detail_params("(SomeName)");
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].1, "SomeName");
        assert_eq!(params[0].2, "");
    }

    #[test]
    fn parse_detail_params_nested_parens_in_type() {
        let params = parse_detail_params("(Items: Dictionary of [Integer, Text]; Flag: Boolean)");
        assert_eq!(params.len(), 2);
        assert_eq!(params[0].1, "Items");
        assert_eq!(params[1].1, "Flag");
    }

    #[test]
    fn parse_detail_params_skips_blank_segments() {
        let params = parse_detail_params("(A: Integer; )");
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].1, "A");
    }

    #[test]
    fn is_procedure_symbol_true_only_for_function_and_event() {
        assert!(is_procedure_symbol(AlSymbolKind::Function));
        assert!(is_procedure_symbol(AlSymbolKind::Event));
        assert!(!is_procedure_symbol(AlSymbolKind::Method));
        assert!(!is_procedure_symbol(AlSymbolKind::Field));
        assert!(!is_procedure_symbol(AlSymbolKind::Variable));
    }

    #[test]
    fn scope_label_covers_all_variants() {
        use al_syntax::type_resolver::VariableScope as V;
        assert_eq!(scope_label(&V::Local), "local variable");
        assert_eq!(scope_label(&V::Parameter), "parameter");
        assert_eq!(scope_label(&V::Global), "global variable");
        assert_eq!(scope_label(&V::SelfImplicit), "self");
        assert_eq!(scope_label(&V::TriggerImplicit), "trigger variable");
    }

    #[test]
    fn position_roundtrips_through_syntax() {
        let p = Position {
            line: 9,
            character: 11,
        };
        let syn: al_syntax::types::SyntaxPosition = p.into();
        assert_eq!(syn.line, 9);
        assert_eq!(syn.character, 11);
        let back: Position = syn.into();
        assert_eq!(back, p);
    }

    #[test]
    fn range_roundtrips_through_syntax() {
        let r = Range {
            start: Position {
                line: 0,
                character: 0,
            },
            end: Position {
                line: 5,
                character: 6,
            },
        };
        let syn: al_syntax::types::SyntaxRange = r.into();
        let back: Range = syn.into();
        assert_eq!(back, r);
    }

    #[test]
    fn syntax_symbol_kind_key_maps_to_struct() {
        use al_syntax::types::SyntaxSymbolKind as S;
        let k: AlSymbolKind = S::Key.into();
        assert_eq!(k, AlSymbolKind::Struct);
        let f: AlSymbolKind = S::Function.into();
        assert_eq!(f, AlSymbolKind::Function);
    }

    #[test]
    fn syntax_folding_range_kind_converts() {
        use al_syntax::types::SyntaxFoldingRangeKind as S;
        assert_eq!(
            AlFoldingRangeKind::from(S::Comment),
            AlFoldingRangeKind::Comment
        );
        assert_eq!(
            AlFoldingRangeKind::from(S::Imports),
            AlFoldingRangeKind::Imports
        );
        assert_eq!(
            AlFoldingRangeKind::from(S::Region),
            AlFoldingRangeKind::Region
        );
    }
}

// Syntax-layer to query DTO conversions. Transport conversions remain at the
// LSP boundary.

impl From<al_syntax::types::SyntaxSymbolKind> for AlSymbolKind {
    fn from(k: al_syntax::types::SyntaxSymbolKind) -> Self {
        use al_syntax::types::SyntaxSymbolKind as S;
        match k {
            S::File => AlSymbolKind::File,
            S::Module => AlSymbolKind::Module,
            S::Namespace => AlSymbolKind::Namespace,
            S::Class => AlSymbolKind::Class,
            S::Method => AlSymbolKind::Method,
            S::Property => AlSymbolKind::Property,
            S::Field => AlSymbolKind::Field,
            S::Constructor => AlSymbolKind::Constructor,
            S::Enum => AlSymbolKind::Enum,
            S::EnumMember => AlSymbolKind::EnumMember,
            S::Interface => AlSymbolKind::Interface,
            S::Function => AlSymbolKind::Function,
            S::Variable => AlSymbolKind::Variable,
            S::Constant => AlSymbolKind::Constant,
            S::String => AlSymbolKind::String,
            S::Number => AlSymbolKind::Number,
            S::Boolean => AlSymbolKind::Boolean,
            S::Array => AlSymbolKind::Array,
            S::Object => AlSymbolKind::Object,
            S::Struct => AlSymbolKind::Struct,
            S::Event => AlSymbolKind::Event,
            S::Operator => AlSymbolKind::Operator,
            S::TypeParameter => AlSymbolKind::TypeParameter,
            S::Key => AlSymbolKind::Struct,
        }
    }
}

impl From<al_syntax::types::SyntaxDocumentSymbol> for AlDocumentSymbol {
    fn from(s: al_syntax::types::SyntaxDocumentSymbol) -> Self {
        Self {
            name: s.name,
            detail: s.detail,
            kind: s.kind.into(),
            range: s.range.into(),
            selection_range: s.selection_range.into(),
            children: s.children.map(|v| v.into_iter().map(Into::into).collect()),
        }
    }
}

impl From<al_syntax::types::SyntaxFoldingRangeKind> for AlFoldingRangeKind {
    fn from(k: al_syntax::types::SyntaxFoldingRangeKind) -> Self {
        use al_syntax::types::SyntaxFoldingRangeKind as S;
        match k {
            S::Comment => AlFoldingRangeKind::Comment,
            S::Imports => AlFoldingRangeKind::Imports,
            S::Region => AlFoldingRangeKind::Region,
        }
    }
}

impl From<al_syntax::types::SyntaxFoldingRange> for AlFoldingRange {
    fn from(r: al_syntax::types::SyntaxFoldingRange) -> Self {
        Self {
            start_line: r.start_line,
            start_character: r.start_character,
            end_line: r.end_line,
            end_character: r.end_character,
            kind: r.kind.map(Into::into),
        }
    }
}
