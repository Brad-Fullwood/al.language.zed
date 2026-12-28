//! Bulk fix planning for AL projects.
//!
//! Each `plan_*` function reads the project and returns a [`BulkFixPlan`]: the
//! original and updated text of every file it would change. Applying the plan
//! belongs to the caller, because the only caller that writes (the daemon's
//! `fix.*` methods) must go through the workspace refresh protocol so the
//! document store, the file index and the generation counter stay in step.
//!
//! - `plan_application_area` — add ApplicationArea to page fields/actions missing it
//! - `plan_tooltips` — add ToolTip to page fields from symbol data
//! - `plan_data_classification` — add DataClassification to table fields

use std::path::{Path, PathBuf};

use serde::Serialize;

/// Why a bulk fix could not be planned.
#[derive(Debug, thiserror::Error)]
pub enum BulkFixError {
    /// The caller's value or tooltip list cannot be written into AL.
    #[error("{0}")]
    InvalidInput(String),
    /// The project could not be read: a scan limit or a disk fault, which
    /// the caller reports differently (the user can narrow one of them).
    #[error(transparent)]
    Scan(#[from] al_source::file_index::ScanError),
    /// The project's source cannot be changed safely: malformed AL, a file
    /// with no object, or a transformation that would produce invalid AL.
    #[error("{0}")]
    Refused(String),
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkFixResult {
    /// Files that were modified (or would be modified in dry-run).
    pub modified_files: Vec<String>,
    /// Total number of changes applied (or would be applied).
    pub changes_count: usize,
    /// Whether this was a dry-run (no files were written).
    pub dry_run: bool,
}

#[derive(Debug, Clone)]
pub struct BulkFixChange {
    pub path: PathBuf,
    pub original: String,
    pub updated: String,
    pub changes_count: usize,
}

#[derive(Debug, Clone)]
pub struct BulkFixPlan {
    pub changes: Vec<BulkFixChange>,
}

impl BulkFixPlan {
    #[must_use]
    pub fn result(&self, dry_run: bool) -> BulkFixResult {
        BulkFixResult {
            modified_files: self
                .changes
                .iter()
                .map(|change| change.path.display().to_string())
                .collect(),
            changes_count: self.changes.iter().map(|change| change.changes_count).sum(),
            dry_run,
        }
    }
}

pub fn plan_application_area(project_dir: &Path, value: &str) -> Result<BulkFixPlan, BulkFixError> {
    validate_property_value(value, "ApplicationArea")?;
    build_plan(project_dir, |source, tree| {
        inject_application_area(source, tree, value)
    })
}

pub fn plan_tooltips(
    project_dir: &Path,
    tooltips: &[(String, String)],
) -> Result<BulkFixPlan, BulkFixError> {
    let mut normalized = std::collections::BTreeMap::new();
    for (field, tooltip) in tooltips {
        let field = field.trim();
        if field.is_empty() {
            return Err(BulkFixError::InvalidInput(
                "Tooltip source field name must not be empty".to_string(),
            ));
        }
        if tooltip.trim().is_empty() {
            return Err(BulkFixError::InvalidInput(format!(
                "Tooltip for field '{field}' must not be empty"
            )));
        }
        let key = field.to_ascii_lowercase();
        if normalized.insert(key, tooltip.clone()).is_some() {
            return Err(BulkFixError::InvalidInput(format!(
                "Tooltip source contains duplicate field name '{field}'"
            )));
        }
    }
    build_plan(project_dir, |source, tree| {
        inject_tooltips(source, tree, &normalized)
    })
}

pub fn plan_data_classification(
    project_dir: &Path,
    value: &str,
) -> Result<BulkFixPlan, BulkFixError> {
    validate_property_value(value, "DataClassification")?;
    build_plan(project_dir, |source, tree| {
        inject_data_classification(source, tree, value)
    })
}

fn is_page_kind(kind: &str) -> bool {
    matches!(
        kind.to_ascii_lowercase().as_str(),
        "page"
            | "pageextension"
            | "report"
            | "reportextension"
            | "requestpage"
            | "pagecustomization"
    )
}

fn is_table_kind(kind: &str) -> bool {
    matches!(
        kind.to_ascii_lowercase().as_str(),
        "table" | "tableextension"
    )
}

fn validate_property_value(value: &str, property: &str) -> Result<(), BulkFixError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(BulkFixError::InvalidInput(format!(
            "{property} value must not be empty"
        )));
    }
    if trimmed
        .chars()
        .any(|character| matches!(character, ';' | '{' | '}' | '=' | '\r' | '\n'))
        || trimmed.contains("//")
        || trimmed.contains("/*")
        || trimmed.contains("*/")
    {
        return Err(BulkFixError::InvalidInput(format!(
            "{property} value contains characters that cannot appear in an AL property value"
        )));
    }
    Ok(())
}

fn build_plan<F>(project_dir: &Path, transform: F) -> Result<BulkFixPlan, BulkFixError>
where
    F: Fn(&str, &tree_sitter::Tree) -> Result<(String, usize), String>,
{
    // Discovery goes through the source index's walker so a bulk fix cannot
    // disagree with the workspace about which paths belong to the project.
    let files = al_source::file_index::collect_al_files(project_dir)?;
    // Only used to look up each file's `preprocessorSymbols` from its app.json.
    let apps = al_source::file_index::FileIndex::new();
    let mut changes = Vec::new();
    for path in files {
        let source = al_source::file_index::read_source_file(&path)?.ok_or_else(|| {
            BulkFixError::Refused(format!("Workspace source disappeared: {}", path.display()))
        })?;
        let symbols = apps.preprocessor_symbols_for(&path);
        let parsed = al_syntax::AlParser::parse_quick_with_symbols(&source, &symbols);
        if parsed.tree.root_node().has_error() {
            let details = parsed
                .errors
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
                .collect::<Vec<_>>()
                .join("; ");
            return Err(BulkFixError::Refused(format!(
                "Bulk fix refused malformed AL source '{}': {}",
                path.display(),
                if details.is_empty() {
                    "tree-sitter reported an error node"
                } else {
                    &details
                }
            )));
        }
        if al_syntax::find_object_declaration(&parsed.tree, &source).is_none() {
            return Err(BulkFixError::Refused(format!(
                "Bulk fix refused '{}': no complete AL object declaration was found",
                path.display()
            )));
        }
        let (updated, changes_count) = transform(&source, &parsed.tree)
            .map_err(|error| BulkFixError::Refused(format!("{}: {error}", path.display())))?;
        if (changes_count == 0) != (updated == source) {
            return Err(BulkFixError::Refused(format!(
                "Bulk-fix transformation integrity mismatch for '{}'",
                path.display()
            )));
        }
        if changes_count > 0 {
            let verification = al_syntax::AlParser::parse_quick_with_symbols(&updated, &symbols);
            if verification.tree.root_node().has_error()
                || al_syntax::find_object_declaration(&verification.tree, &updated).is_none()
            {
                return Err(BulkFixError::Refused(format!(
                    "Bulk fix generated invalid AL for '{}'; no files were changed",
                    path.display()
                )));
            }
            changes.push(BulkFixChange {
                path,
                original: source,
                updated,
                changes_count,
            });
        }
    }
    Ok(BulkFixPlan { changes })
}

#[derive(Debug, Clone)]
pub(crate) struct AstObjectSection {
    pub header_segments: Vec<String>,
    record_field: Option<String>,
    pub properties: std::collections::BTreeMap<String, String>,
    pub line: u32,
    close_byte: usize,
    section_indent: String,
    child_indent_suffix: String,
}

/// The sections named by `target_keywords` in every object of the file whose
/// kind passes `object_kind`. A file can declare a table and its page, and a
/// table fix must not touch the page's fields.
fn collect_sections_in_objects(
    tree: &tree_sitter::Tree,
    source: &str,
    object_kind: fn(&str) -> bool,
    target_keywords: &[&str],
) -> Result<Vec<AstObjectSection>, String> {
    if tree.root_node().has_error() {
        return Err("cannot inspect sections in malformed AL source".to_string());
    }
    let root = tree.root_node();
    let mut sections = Vec::new();
    for object in al_syntax::find_object_declarations(tree, source) {
        if !object_kind(&object.kind) {
            continue;
        }
        let node = root
            .descendant_for_byte_range(object.range.start_byte, object.range.end_byte)
            .ok_or_else(|| format!("object '{}' has no syntax node", object.name))?;
        sections.extend(collect_ast_sections_in(node, source, target_keywords)?);
    }
    Ok(sections)
}

/// The sections named by `target_keywords` inside one subtree, so a caller
/// asking about one of two tables in a file gets only that table's fields.
pub(crate) fn collect_ast_sections_in(
    node: tree_sitter::Node<'_>,
    source: &str,
    target_keywords: &[&str],
) -> Result<Vec<AstObjectSection>, String> {
    if node.has_error() {
        return Err("cannot inspect sections in malformed AL source".to_string());
    }
    let mut sections = Vec::new();
    collect_ast_sections_from_node(node, source, target_keywords, &mut sections)?;
    Ok(sections)
}

/// Walks with an explicit stack, so deeply nested blocks cannot overflow the
/// thread stack. Children are pushed in reverse to keep document order.
fn collect_ast_sections_from_node(
    root: tree_sitter::Node<'_>,
    source: &str,
    target_keywords: &[&str],
    sections: &mut Vec<AstObjectSection>,
) -> Result<(), String> {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "object_section" {
            let keyword_node = node
                .child_by_field_name("keyword")
                .ok_or_else(|| "object section has no keyword node".to_string())?;
            let keyword = keyword_node
                .utf8_text(source.as_bytes())
                .map_err(|error| format!("object-section keyword is not UTF-8: {error}"))?
                .trim()
                .to_ascii_lowercase();
            if target_keywords
                .iter()
                .any(|target| keyword.eq_ignore_ascii_case(target))
            {
                sections.push(parse_ast_section(node, source, keyword)?);
            }
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.named_children(&mut cursor).collect();
        stack.extend(children.into_iter().rev());
    }
    Ok(())
}

fn parse_ast_section(
    node: tree_sitter::Node<'_>,
    source: &str,
    keyword: String,
) -> Result<AstObjectSection, String> {
    let body = node
        .child_by_field_name("body")
        .ok_or_else(|| format!("{keyword} section has no body"))?;
    let close = (0..body.child_count())
        .rev()
        .filter_map(|index| body.child(index))
        .find(|child| child.kind() == "}")
        .ok_or_else(|| format!("{keyword} section body has no closing brace"))?;
    let close_byte = close.start_byte();
    let section_indent = line_indentation(source, node.start_byte())?;
    let closing_indent = line_indentation(source, close_byte)?;
    let mut child_indent_suffix = None;
    let mut properties = std::collections::BTreeMap::new();
    let mut body_cursor = body.walk();
    for child in body.named_children(&mut body_cursor) {
        let child_indent = line_indentation(source, child.start_byte())?;
        if child_indent.starts_with(&closing_indent) && child_indent.len() > closing_indent.len() {
            child_indent_suffix
                .get_or_insert_with(|| child_indent[closing_indent.len()..].to_string());
        }
        if child.kind() != "property_assignment" {
            continue;
        }
        let name_node = child
            .child_by_field_name("name")
            .ok_or_else(|| format!("{keyword} property has no name node"))?;
        let name = name_node
            .utf8_text(source.as_bytes())
            .map_err(|error| format!("{keyword} property name is not UTF-8: {error}"))?
            .trim()
            .to_string();
        let value = child
            .child_by_field_name("value")
            .map(|value| {
                value
                    .utf8_text(source.as_bytes())
                    .map(str::trim)
                    .map(str::to_string)
                    .map_err(|error| format!("{keyword} property value is not UTF-8: {error}"))
            })
            .transpose()?
            .unwrap_or_default();
        let normalized = name.to_ascii_lowercase();
        if properties.insert(normalized, value).is_some() {
            return Err(format!(
                "{keyword} section contains duplicate property '{name}'"
            ));
        }
    }

    let mut node_cursor = node.walk();
    let header = node
        .named_children(&mut node_cursor)
        .find(|child| child.kind() == "parenthesized_block");
    let header_segments = header
        .map(|header| split_header_segments(header, source))
        .transpose()?
        .unwrap_or_default();
    Ok(AstObjectSection {
        header_segments,
        record_field: header.and_then(|head| record_field_source(head, source)),
        properties,
        line: u32::try_from(node.start_position().row + 1)
            .map_err(|_| "section line exceeds u32".to_string())?,
        close_byte,
        section_indent,
        child_indent_suffix: child_indent_suffix.unwrap_or_else(|| "    ".to_string()),
    })
}

fn split_header_segments(
    header: tree_sitter::Node<'_>,
    source: &str,
) -> Result<Vec<String>, String> {
    let open = header
        .child(0)
        .filter(|node| node.kind() == "(")
        .ok_or_else(|| "section header has no opening parenthesis".to_string())?;
    let close = (0..header.child_count())
        .rev()
        .filter_map(|index| header.child(index))
        .find(|node| node.kind() == ")")
        .ok_or_else(|| "section header has no closing parenthesis".to_string())?;
    let mut start = open.end_byte();
    let mut segments = Vec::new();
    let mut segment = String::new();
    for index in 0..header.child_count() {
        let child = header
            .child(index)
            .ok_or_else(|| "section header child disappeared".to_string())?;
        // A comment separates tokens. Keep directives and inactive text intact.
        if child.kind() == "comment" || child.kind() == "semicolon" || child == close {
            segment.push_str(
                source
                    .get(start..child.start_byte())
                    .ok_or_else(|| "section header byte range is invalid".to_string())?,
            );
            if child.kind() == "comment" {
                segment.push(' ');
            } else {
                segments.push(segment.trim().to_string());
                segment.clear();
            }
            start = child.end_byte();
        }
    }
    Ok(segments)
}

fn line_indentation(source: &str, byte: usize) -> Result<String, String> {
    if byte > source.len() || !source.is_char_boundary(byte) {
        return Err("AST byte offset is outside the UTF-8 source".to_string());
    }
    let line_start = source[..byte].rfind('\n').map_or(0, |index| index + 1);
    let prefix = &source[line_start..byte];
    Ok(prefix
        .chars()
        .take_while(|character| matches!(character, ' ' | '\t'))
        .collect())
}

#[derive(Debug)]
struct Insertion {
    offset: usize,
    text: String,
}

fn property_insertion(
    source: &str,
    section: &AstObjectSection,
    property: &str,
) -> Result<Insertion, String> {
    let line_start = source[..section.close_byte]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let before_close = source
        .get(line_start..section.close_byte)
        .ok_or_else(|| "section closing-brace byte range is invalid".to_string())?;
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let text = if before_close.trim().is_empty() {
        format!(
            "{}{property}{newline}{}",
            section.child_indent_suffix, before_close
        )
    } else {
        format!(
            "{newline}{}{}{property}{newline}{}",
            section.section_indent, section.child_indent_suffix, section.section_indent
        )
    };
    Ok(Insertion {
        offset: section.close_byte,
        text,
    })
}

fn apply_insertions(source: &str, mut insertions: Vec<Insertion>) -> Result<String, String> {
    insertions.sort_by_key(|insertion| std::cmp::Reverse(insertion.offset));
    for pair in insertions.windows(2) {
        if pair[0].offset == pair[1].offset {
            return Err("multiple properties target the same section insertion point".to_string());
        }
    }
    let mut output = source.to_string();
    for insertion in insertions {
        if insertion.offset > output.len() || !output.is_char_boundary(insertion.offset) {
            return Err("property insertion byte offset is invalid".to_string());
        }
        output.insert_str(insertion.offset, &insertion.text);
    }
    Ok(output)
}

fn normalize_property_atom(value: &str) -> String {
    value
        .trim()
        .trim_matches(['\'', '"'])
        .trim()
        .to_ascii_lowercase()
}

fn normalize_tooltip_text(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        value[1..value.len() - 1].replace("''", "'")
    } else {
        value.to_string()
    }
}

/// Give `value` the "Specifies " opening that UICop AA0218 asks for, unless it
/// already has one.
///
/// The sole caller reads the base-app table field's own `ToolTip` property,
/// which follows that convention already, so prefixing unconditionally wrote
/// `Specifies Specifies the number of the customer.` across every matching
/// page field in the project. A value that merely starts with the same letters
/// ("Specification number") still gets the prefix.
///
/// The prefix is counted in characters. A tooltip read from a package is in
/// the package's language, and slicing the first nine bytes of
/// `Spécifié le numéro` lands inside an `é`.
fn with_specifies_prefix(value: &str) -> String {
    const PREFIX: &str = "Specifies";
    let already_prefixed = value
        .char_indices()
        .nth(PREFIX.chars().count())
        .is_some_and(|(byte, following)| {
            following.is_whitespace() && value[..byte].eq_ignore_ascii_case(PREFIX)
        });
    if already_prefixed {
        value.to_string()
    } else {
        format!("{PREFIX} {value}")
    }
}

fn record_field_source(header: tree_sitter::Node<'_>, source: &str) -> Option<String> {
    // section_source sees only the active branch. A shared body must not
    // acquire a tooltip derived from one of several possible sources.
    // tree-sitter attaches a conditional around the entire parenthesized
    // header to the field itself. A conditional property can also hide a
    // tooltip in the body. Stay within this field so sibling branches work.
    let field = header.parent()?;
    let body = field.child_by_field_name("body")?;
    if [field, header, body].into_iter().any(|part| {
        part.named_children(&mut part.walk())
            .any(|child| matches!(child.kind(), "directive" | "inactive_code"))
    }) {
        return None;
    }
    let binding = al_syntax::binding::section_source(field, source.as_bytes())?;
    let receiver = binding.receiver?.utf8_text(source.as_bytes()).ok()?;
    if !receiver.eq_ignore_ascii_case("rec") {
        return None;
    }
    al_syntax::node_text_clean(binding.member, source.as_bytes())
}

pub(crate) fn parse_identifier(source: &str) -> Option<String> {
    let source = source.trim();
    if source.len() >= 2 && source.starts_with('"') && source.ends_with('"') {
        let inner = &source[1..source.len() - 1];
        if inner.is_empty() {
            None
        } else {
            Some(inner.replace("\"\"", "\""))
        }
    } else if !source.is_empty()
        && source
            .chars()
            .all(|character| character == '_' || character.is_alphanumeric())
    {
        Some(source.to_string())
    } else {
        None
    }
}

fn inject_application_area(
    source: &str,
    tree: &tree_sitter::Tree,
    value: &str,
) -> Result<(String, usize), String> {
    let sections = collect_sections_in_objects(tree, source, is_page_kind, &["field", "action"])?;
    let mut insertions = Vec::new();
    for section in sections {
        if !section.properties.contains_key("applicationarea") {
            insertions.push(property_insertion(
                source,
                &section,
                &format!("ApplicationArea = {value};"),
            )?);
        }
    }
    let count = insertions.len();
    Ok((apply_insertions(source, insertions)?, count))
}

fn inject_tooltips(
    source: &str,
    tree: &tree_sitter::Tree,
    tooltips: &std::collections::BTreeMap<String, String>,
) -> Result<(String, usize), String> {
    let sections = collect_sections_in_objects(tree, source, is_page_kind, &["field"])?;
    let mut insertions = Vec::new();
    for section in sections {
        if section.properties.contains_key("tooltip") {
            continue;
        }
        section
            .header_segments
            .get(1)
            .ok_or_else(|| format!("field on line {} has no source expression", section.line))?;
        let Some(field_name) = section.record_field.as_deref() else {
            continue;
        };
        let Some(tooltip) = tooltips.get(&field_name.to_ascii_lowercase()) else {
            continue;
        };
        let escaped = with_specifies_prefix(&normalize_tooltip_text(tooltip)).replace('\'', "''");
        insertions.push(property_insertion(
            source,
            &section,
            &format!("ToolTip = '{escaped}';"),
        )?);
    }
    let count = insertions.len();
    Ok((apply_insertions(source, insertions)?, count))
}

fn inject_data_classification(
    source: &str,
    tree: &tree_sitter::Tree,
    value: &str,
) -> Result<(String, usize), String> {
    let sections = collect_sections_in_objects(tree, source, is_table_kind, &["field"])?;
    let mut insertions = Vec::new();
    for section in sections {
        if section.properties.contains_key("dataclassification") {
            continue;
        }
        if section
            .properties
            .get("fieldclass")
            .is_some_and(|field_class| {
                matches!(
                    normalize_property_atom(field_class).as_str(),
                    "flowfield" | "flowfilter"
                )
            })
        {
            continue;
        }
        insertions.push(property_insertion(
            source,
            &section,
            &format!("DataClassification = {value};"),
        )?);
    }
    let count = insertions.len();
    Ok((apply_insertions(source, insertions)?, count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulk_fix_applies_per_object() {
        let source = "table 50100 T { fields { field(1; Id; Integer) { } } }\n\
page 50100 P { layout { area(Content) { field(Id; Rec.Id) { } } } }\n";
        let tree = parse(source);

        let (classified, count) =
            inject_data_classification(source, &tree, "CustomerContent").unwrap();
        assert_eq!(count, 1, "{classified}");
        let page_start = classified.find("page 50100").unwrap();
        assert!(classified[..page_start].contains("DataClassification = CustomerContent;"));
        assert!(!classified[page_start..].contains("DataClassification"));

        let (with_area, count) = inject_application_area(source, &tree, "All").unwrap();
        assert_eq!(count, 1, "{with_area}");
        let page_start = with_area.find("page 50100").unwrap();
        assert!(!with_area[..page_start].contains("ApplicationArea"));
        assert!(with_area[page_start..].contains("ApplicationArea = All;"));
    }

    /// A file whose active branch depends on the app's `preprocessorSymbols`
    /// parses with those symbols, so the plan does not refuse it.
    #[test]
    fn plan_parses_files_with_the_app_preprocessor_symbols() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.json"),
            r#"{"id":"00000000-0000-0000-0000-000000000001","name":"a","preprocessorSymbols":["CLEAN24"]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("T.Table.al"),
            "table 50100 T\n{\n    fields\n    {\n#if CLEAN24\n        field(1; Id; Integer) { }\n#else\n        field(1; Id; Integer) { ((( }\n#endif\n    }\n}\n",
        )
        .unwrap();

        let plan = plan_data_classification(dir.path(), "CustomerContent").unwrap();

        assert_eq!(plan.changes.len(), 1);
    }

    fn parse(source: &str) -> tree_sitter::Tree {
        let parsed = al_syntax::AlParser::parse_quick(source);
        assert!(
            !parsed.tree.root_node().has_error(),
            "fixture must parse: {:?}",
            parsed.errors
        );
        parsed.tree
    }

    fn tooltip_map(field: &str, value: &str) -> std::collections::BTreeMap<String, String> {
        [(field.to_ascii_lowercase(), value.to_string())]
            .into_iter()
            .collect()
    }

    #[test]
    fn add_application_area_to_page_fields() {
        let source = r#"page 50100 "Test Page"
{
    layout
    {
        area(Content)
        {
            field(myField; Rec."No.")
            {
                Caption = 'No';
            }
        }
    }
}
"#;
        let (result, changes) = inject_application_area(source, &parse(source), "All").unwrap();
        assert_eq!(changes, 1);
        assert!(result.contains("ApplicationArea = All;"));
    }

    #[test]
    fn add_application_area_skips_existing() {
        let source = r#"page 50100 "Test Page"
{
    layout
    {
        area(Content)
        {
            field(myField; Rec."No.")
            {
                ApplicationArea = All;
                Caption = 'No';
            }
        }
    }
}
"#;
        let (_result, changes) = inject_application_area(source, &parse(source), "All").unwrap();
        assert_eq!(changes, 0);
    }

    #[test]
    fn application_area_uses_only_the_target_sections_direct_properties() {
        let source = r#"page 50100 "Test Page"
{
    layout
    {
        area(Content)
        {
            group(General)
            {
                ApplicationArea = Basic;
                field(myField; Rec."No.")
                {
                    Caption = 'ApplicationArea = All; { not a brace }';
                    // ApplicationArea = Suite;
                    trigger OnValidate()
                    begin
                        Message('ApplicationArea');
                    end;
                }
            }
        }
    }
}
"#;
        let (result, changes) = inject_application_area(source, &parse(source), "All").unwrap();
        assert_eq!(changes, 1);
        let result_tree = parse(&result);
        let fields = collect_ast_sections_in(result_tree.root_node(), &result, &["field"]).unwrap();
        assert_eq!(fields.len(), 1);
        assert_eq!(
            fields[0].properties.get("applicationarea"),
            Some(&"All".to_string())
        );
    }

    #[test]
    fn application_area_handles_inline_sections() {
        let source = r#"page 50100 "Test Page"
{
    layout
    {
        area(Content)
        {
            field(myField; Rec."No.") { Caption = 'No.'; }
        }
    }
}
"#;
        let (result, changes) = inject_application_area(source, &parse(source), "All").unwrap();
        assert_eq!(changes, 1);
        assert!(result.contains("ApplicationArea = All;"));
        assert!(!parse(&result).root_node().has_error());
    }

    #[test]
    fn application_area_preserves_crlf_line_endings() {
        let source = "page 50100 \"Test Page\"\r\n{\r\n    layout\r\n    {\r\n        area(Content)\r\n        {\r\n            field(myField; Rec.\"No.\")\r\n            {\r\n            }\r\n        }\r\n    }\r\n}\r\n";
        let (result, changes) = inject_application_area(source, &parse(source), "All").unwrap();
        assert_eq!(changes, 1);
        assert!(
            !result.replace("\r\n", "").contains('\n'),
            "insertion introduced a bare LF"
        );
        assert!(!parse(&result).root_node().has_error());
    }

    #[test]
    fn add_data_classification_to_table_fields() {
        let source = r#"table 50100 "My Table"
{
    fields
    {
        field(1; "No."; Code[20])
        {
            Caption = 'No.';
        }
    }
}
"#;
        let (result, changes) =
            inject_data_classification(source, &parse(source), "CustomerContent").unwrap();
        assert_eq!(changes, 1);
        assert!(result.contains("DataClassification = CustomerContent;"));
    }

    #[test]
    fn add_data_classification_skips_existing() {
        let source = r#"table 50100 "My Table"
{
    fields
    {
        field(1; "No."; Code[20])
        {
            DataClassification = CustomerContent;
        }
    }
}
"#;
        let (_result, changes) =
            inject_data_classification(source, &parse(source), "CustomerContent").unwrap();
        assert_eq!(changes, 0);
    }

    #[test]
    fn add_data_classification_skips_flow_fields() {
        let source = r#"table 50100 "My Table"
{
    fields
    {
        field(1; "Balance"; Decimal)
        {
            FieldClass = FlowField;
            CalcFormula = Sum("Entry"."Amount");
        }
    }
}
"#;
        let (_result, changes) =
            inject_data_classification(source, &parse(source), "CustomerContent").unwrap();
        assert_eq!(changes, 0);
    }

    #[test]
    fn data_classification_ignores_property_text_in_comments_and_strings() {
        let source = r#"table 50100 "My Table"
{
    fields
    {
        field(1; "No."; Code[20])
        {
            Caption = 'DataClassification = SystemMetadata; { literal }';
            // DataClassification = CustomerContent;
        }
    }
}
"#;
        let (result, changes) =
            inject_data_classification(source, &parse(source), "CustomerContent").unwrap();
        assert_eq!(changes, 1);
        assert_eq!(
            result
                .matches("DataClassification = CustomerContent;")
                .count(),
            2,
            "the comment plus one inserted property should remain"
        );
        assert!(!parse(&result).root_node().has_error());
    }

    #[test]
    fn object_kind_filters_are_exact() {
        assert!(is_page_kind("page"));
        assert!(is_page_kind("PageExtension"));
        assert!(!is_page_kind("table"));
        assert!(is_table_kind("table"));
        assert!(is_table_kind("TableExtension"));
        assert!(!is_table_kind("page"));
    }

    #[test]
    fn record_field_source_requires_a_simple_rec_member() {
        for (expression, expected) in [
            ("Rec.\"No.\"", Some("No.")),
            ("rec.Name", Some("Name")),
            ("SomeVariable", None),
            ("Other.Name", None),
            ("Rec.Name.ToString()", None),
            (r#"Rec."A""B""#, Some("A\"B")),
        ] {
            let source = format!(
                "page 50100 P {{ layout {{ area(Content) {{ field(F; {expression}) {{}} }} }} }}"
            );
            let sections =
                collect_sections_in_objects(&parse(&source), &source, is_page_kind, &["field"])
                    .unwrap();
            assert_eq!(sections.len(), 1);
            assert_eq!(
                sections[0].record_field.as_deref(),
                expected,
                "{expression}"
            );
        }
    }

    #[test]
    fn tooltips_skip_conditional_sources_and_computed_quoted_members() {
        let source = r#"page 50100 P {
    layout { area(Content) {
        field(Display;
#if ALT
            Rec.Address
#else
            Rec.Name
#endif
        ) {}
        field
#if ALT
            (Shared; /* keep */ Rec.Address)
#else
            (Shared; /* keep */ Rec.Name)
#endif
        {}
        field(ConditionalTip; /* keep */ Rec.Name) {
#if ALT
            ToolTip = 'Address';
#endif
        }
        field(OtherTotal; Rec."A"+Rec."B") {}
        field(Total; /*c*/ Rec."A"+Rec."B") {}
    } }
}
"#;
        let mut tips = tooltip_map("Name", "the name.");
        tips.extend(tooltip_map("Address", "the address."));
        tips.extend(tooltip_map(r#"A"+Rec."B"#, "a different field."));
        for symbols in [vec![], vec!["ALT".to_string()]] {
            let parsed = al_syntax::AlParser::parse_quick_with_symbols(source, &symbols);
            assert!(!parsed.tree.root_node().has_error(), "{:?}", parsed.errors);
            let (updated, count) = inject_tooltips(source, &parsed.tree, &tips).unwrap();
            assert_eq!(count, 0);
            assert_eq!(updated, source);
        }
    }

    #[test]
    fn tooltips_match_commented_members_without_changing_trivia_or_other_controls() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Demo.Page.al");
        let source = r#"page 50100 "Demo Card" {
    SourceTable = Demo;
    layout { area(Content) { group("Details") {
#if DISABLED
        field("Disabled"; Rec."No.") {}
#else
        field("Inline 🎯"; /* ; */ Rec."No.") {}
        field("Split";
            Rec. // keep
            "No.") {
        }
        field("Existing"; Rec."No.") { ToolTip = 'Mine'; }
        field("Calculated"; Rec."No." + 'x') {}
#endif
    } } }
}
"#
        .replace('\n', "\r\n");
        std::fs::write(&path, &source).unwrap();
        let tips = [("No.".to_string(), "the number.".to_string())];
        let plan = plan_tooltips(dir.path(), &tips).unwrap();
        assert_eq!(plan.changes.len(), 1);
        let change = &plan.changes[0];
        assert_eq!(change.changes_count, 2);
        let property = "            ToolTip = 'Specifies the number.';\r\n        ";
        let expected = source
            .replace(
                "*/ Rec.\"No.\") {}",
                &format!("*/ Rec.\"No.\") {{\r\n{property}}}"),
            )
            .replace(
                "\"No.\") {\r\n        }",
                &format!("\"No.\") {{\r\n{property}}}"),
            );
        assert_eq!(change.updated, expected);
        std::fs::write(&path, &change.updated).unwrap();
        assert!(plan_tooltips(dir.path(), &tips).unwrap().changes.is_empty());
    }

    #[test]
    fn inject_tooltips_adds_missing_tooltip() {
        let source = r#"page 50100 "Test"
{
    layout
    {
        area(Content)
        {
            field(no; Rec."No.")
            {
                ApplicationArea = All;
            }
        }
    }
}
"#;
        let tooltips = tooltip_map("No.", "the item number");
        let (result, changes) = inject_tooltips(source, &parse(source), &tooltips).unwrap();
        assert_eq!(changes, 1);
        assert!(
            result.contains("                ToolTip = 'Specifies the item number';"),
            "{result}"
        );
        assert!(!parse(&result).root_node().has_error());
    }

    /// The only caller reads the base-app field's own `ToolTip`, which by the
    /// UICop AA0218 convention already starts with "Specifies".
    #[test]
    fn inject_tooltips_does_not_repeat_an_existing_specifies_prefix() {
        let source = r#"page 50100 "Test"
{
    layout
    {
        area(Content)
        {
            field(no; Rec."No.")
            {
                ApplicationArea = All;
            }
        }
    }
}
"#;
        for value in [
            "Specifies the number of the customer.",
            "specifies the number of the customer.",
        ] {
            let tooltips = tooltip_map("No.", value);
            let (result, changes) = inject_tooltips(source, &parse(source), &tooltips).unwrap();
            assert_eq!(changes, 1);
            assert!(
                result.contains(&format!("                ToolTip = '{value}';")),
                "{value}: {result}"
            );
            assert!(!parse(&result).root_node().has_error());
        }
    }

    /// A tooltip read from a symbol package is in the package's language. The
    /// prefix check sliced the first nine *bytes*, and byte 9 of
    /// `Spécifié le numéro` is the second byte of an `é`, so the whole
    /// add-tooltips run panicked on a French base application.
    #[test]
    fn inject_tooltips_handles_a_non_ascii_tooltip() {
        let source = r#"page 50100 "Test"
{
    layout
    {
        area(Content)
        {
            field(no; Rec."No.")
            {
                ApplicationArea = All;
            }
        }
    }
}
"#;
        let tooltips = tooltip_map("No.", "Spécifié le numéro");
        let (result, changes) = inject_tooltips(source, &parse(source), &tooltips).unwrap();
        assert_eq!(changes, 1);
        assert!(
            result.contains("ToolTip = 'Specifies Spécifié le numéro';"),
            "{result}"
        );
        assert!(!parse(&result).root_node().has_error());
    }

    /// "Specification" starts with the same letters but is not the prefix.
    #[test]
    fn inject_tooltips_prefixes_a_word_that_merely_starts_with_specifies() {
        let source = r#"page 50100 "Test"
{
    layout
    {
        area(Content)
        {
            field(no; Rec."No.")
            {
                ApplicationArea = All;
            }
        }
    }
}
"#;
        let tooltips = tooltip_map("No.", "Specification number");
        let (result, _) = inject_tooltips(source, &parse(source), &tooltips).unwrap();
        assert!(
            result.contains("                ToolTip = 'Specifies Specification number';"),
            "{result}"
        );
        assert!(!parse(&result).root_node().has_error());
    }

    #[test]
    fn inject_tooltips_skips_existing() {
        let source = r#"page 50100 "Test"
{
    layout
    {
        area(Content)
        {
            field(no; Rec."No.")
            {
                ToolTip = 'My custom tooltip';
            }
        }
    }
}
"#;
        let tooltips = tooltip_map("No.", "the item number");
        let (_result, changes) = inject_tooltips(source, &parse(source), &tooltips).unwrap();
        assert_eq!(changes, 0);
    }

    /// Planning reads the project and touches nothing on disk; writing is the
    /// daemon's job, through the workspace refresh protocol.
    #[test]
    fn planning_reports_changes_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let page_content = "page 50100 \"Test\"\n{\n    layout\n    {\n        area(Content)\n        {\n            field(f; Rec.\"No.\")\n            {\n            }\n        }\n    }\n}\n";
        let page_path = dir.path().join("Test.Page.al");
        std::fs::write(&page_path, page_content).unwrap();

        let plan = plan_application_area(dir.path(), "All").unwrap();
        let result = plan.result(true);
        assert!(result.dry_run);
        assert!(result.changes_count > 0);
        assert_eq!(std::fs::read_to_string(&page_path).unwrap(), page_content);
    }

    #[test]
    fn malformed_file_blocks_the_entire_bulk_fix_plan() {
        let dir = tempfile::tempdir().unwrap();
        let good = "page 50100 \"Good\"\n{\n    layout\n    {\n        area(Content)\n        {\n            field(f; Rec.\"No.\") { }\n        }\n    }\n}\n";
        let good_path = dir.path().join("A.Good.al");
        std::fs::write(&good_path, good).unwrap();
        std::fs::write(
            dir.path().join("Z.Broken.al"),
            "page 50101 Broken { layout { area(Content) { field(",
        )
        .unwrap();

        let error = plan_application_area(dir.path(), "All").unwrap_err();
        assert!(error.to_string().contains("malformed AL source"), "{error}");
        assert_eq!(std::fs::read_to_string(good_path).unwrap(), good);
    }

    /// Every file the plan covers must parse after the edit, or the daemon
    /// would write a broken project.
    #[test]
    fn a_complete_plan_is_parseable_for_every_file_it_covers() {
        let dir = tempfile::tempdir().unwrap();
        let first_path = dir.path().join("First.al");
        let second_path = dir.path().join("Second.al");
        std::fs::write(
            &first_path,
            "page 50100 First { layout { area(Content) { field(a; Rec.A) { } } } }\n",
        )
        .unwrap();
        std::fs::write(
            &second_path,
            "page 50101 Second { layout { area(Content) { field(b; Rec.B) { } } } }\n",
        )
        .unwrap();

        let plan = plan_application_area(dir.path(), "All").unwrap();
        let result = plan.result(false);
        assert!(!result.dry_run);
        assert_eq!(result.changes_count, 2);
        assert_eq!(result.modified_files.len(), 2);
        assert_eq!(plan.changes.len(), 2);
        for change in &plan.changes {
            assert!(change.updated.contains("ApplicationArea = All;"));
            assert!(!parse(&change.updated).root_node().has_error());
        }
        for path in [&first_path, &second_path] {
            assert!(!std::fs::read_to_string(path)
                .unwrap()
                .contains("ApplicationArea"));
        }
    }

    #[test]
    fn duplicate_direct_properties_are_rejected() {
        let source = r#"page 50100 Duplicate
{
    layout
    {
        area(Content)
        {
            field(a; Rec.A)
            {
                ApplicationArea = All;
                ApplicationArea = Basic;
            }
        }
    }
}
"#;
        let error = inject_application_area(source, &parse(source), "All").unwrap_err();
        assert!(
            error.contains("duplicate property 'ApplicationArea'"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn project_walk_does_not_follow_directory_symlinks() {
        let project = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        std::fs::write(
            project.path().join("Inside.al"),
            "codeunit 50100 Inside { }\n",
        )
        .unwrap();
        std::fs::write(
            external.path().join("Outside.al"),
            "codeunit 50101 Outside { }\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(external.path(), project.path().join("linked")).unwrap();

        let files = al_source::file_index::collect_al_files(project.path()).unwrap();
        let expected = project.path().join("Inside.al");
        let outside = external.path().join("Outside.al");
        assert_eq!(files, vec![expected]);
        assert!(!files.contains(&outside));
    }
}
