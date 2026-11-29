//! Architectural linting (.alarch.json rules).
//!
//! Enforce project-specific architectural rules from .alarch.json.

use serde::{Deserialize, Serialize};

use al_workspace::Workspace;
use regex::Regex;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchViolation {
    pub rule_id: String,
    pub message: String,
    pub object: String,
    pub file: String,
    /// One-based source line. Every rule is evaluated against a concrete
    /// workspace source, so absence would be an internal integrity failure.
    pub line: u32,
}

/// Kind of architectural rule.
///
/// `NamingConvention` accepts one Rust-regex pattern in `values`. The legacy
/// `"[A-Z]"` value retains its original “starts with uppercase” meaning.
/// `ForbiddenPattern` values remain case-insensitive literals by default;
/// setting `regex: true` makes them Rust regular expressions instead.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ArchRuleKind {
    NamingConvention,
    ForbiddenPattern,
    RequiredProperty,
    MaxComplexity,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[serde(deny_unknown_fields)]
pub struct ArchRule {
    pub id: String,
    pub description: String,
    pub kind: ArchRuleKind,
    #[serde(default)]
    pub pattern: String,
    #[serde(default)]
    pub values: Vec<String>,
    /// Interpret `ForbiddenPattern` values as regular expressions. Naming
    /// conventions are always regular expressions; other rule kinds reject
    /// this flag so an inapplicable option cannot be silently inert.
    #[serde(default)]
    pub regex: bool,
}

/// The shape `.alarch.json` deserializes into before validation.
///
/// `ArchConfig` converts from this, so every deserialization runs
/// [`ArchConfig::validate`] — reaching `arch_lint` with an unvalidated config
/// used to be possible through plain `serde_json::from_str::<ArchConfig>`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(deny_unknown_fields)]
struct UncheckedArchConfig {
    #[serde(default)]
    rules: Vec<ArchRule>,
}

impl TryFrom<UncheckedArchConfig> for ArchConfig {
    type Error = String;

    fn try_from(unchecked: UncheckedArchConfig) -> Result<Self, Self::Error> {
        let config = Self {
            rules: unchecked.rules,
        };
        config.validate()?;
        Ok(config)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(try_from = "UncheckedArchConfig")]
pub struct ArchConfig {
    pub rules: Vec<ArchRule>,
}

impl ArchConfig {
    pub fn from_json(json: &str) -> Result<Self, String> {
        serde_json::from_str(json).map_err(|e| e.to_string())
    }

    fn validate(&self) -> Result<(), String> {
        for (index, rule) in self.rules.iter().enumerate() {
            let label = if rule.id.trim().is_empty() {
                format!("rule {}", index + 1)
            } else {
                format!("rule '{}'", rule.id)
            };
            if rule.id.trim().is_empty() {
                return Err(format!("{label} must have a non-empty id"));
            }
            if rule.description.trim().is_empty() {
                return Err(format!("{label} must have a non-empty description"));
            }
            match rule.kind {
                ArchRuleKind::NamingConvention => {
                    let [pattern] = rule.values.as_slice() else {
                        return Err(format!(
                            "{label} must provide exactly one naming regular expression"
                        ));
                    };
                    let effective = legacy_naming_regex(pattern);
                    Regex::new(&effective).map_err(|error| {
                        format!(
                            "{label} has invalid naming regular expression '{pattern}': {error}"
                        )
                    })?;
                }
                ArchRuleKind::ForbiddenPattern
                    if rule.values.is_empty() || rule.values.iter().any(|v| v.is_empty()) =>
                {
                    return Err(format!(
                        "{label} must provide at least one non-empty forbidden value"
                    ));
                }
                ArchRuleKind::ForbiddenPattern if rule.regex => {
                    for pattern in &rule.values {
                        Regex::new(pattern).map_err(|error| {
                            format!(
                                "{label} has invalid forbidden regular expression '{pattern}': {error}"
                            )
                        })?;
                    }
                }
                ArchRuleKind::RequiredProperty => {
                    if rule.regex {
                        return Err(format!(
                            "{label} cannot set regex for a required-property rule"
                        ));
                    }
                    let [range] = rule.values.as_slice() else {
                        return Err(format!(
                            "{label} must provide exactly one inclusive ID range"
                        ));
                    };
                    let Some((lo, hi)) = range.split_once('-') else {
                        return Err(format!("{label} has invalid ID range '{range}'"));
                    };
                    if hi.contains('-') {
                        return Err(format!("{label} has invalid ID range '{range}'"));
                    }
                    let lo: u32 = lo
                        .parse()
                        .map_err(|_| format!("{label} has invalid ID range '{range}'"))?;
                    let hi: u32 = hi
                        .parse()
                        .map_err(|_| format!("{label} has invalid ID range '{range}'"))?;
                    if lo > hi {
                        return Err(format!("{label} has descending ID range '{range}'"));
                    }
                }
                ArchRuleKind::MaxComplexity => {
                    if rule.regex {
                        return Err(format!(
                            "{label} cannot set regex for a max-complexity rule"
                        ));
                    }
                    let [threshold] = rule.values.as_slice() else {
                        return Err(format!(
                            "{label} must provide exactly one positive complexity threshold"
                        ));
                    };
                    let threshold: u32 = threshold.parse().map_err(|_| {
                        format!("{label} has invalid complexity threshold '{threshold}'")
                    })?;
                    if threshold == 0 {
                        return Err(format!("{label} has invalid complexity threshold '0'"));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Opinionated, always-on AL architecture rules applied to every workspace
    /// in addition to any `.alarch.json` config (see [`arch_lint`]).
    ///
    /// Each rule encodes a Business Central layering principle that a literal
    /// [`ArchRuleKind::ForbiddenPattern`] can express precisely — the leading
    /// `.` and trailing `(` anchors keep the literal match from firing on
    /// unrelated identifiers (e.g. a user procedure named `Insert`). They are
    /// deliberately conservative: only data-layer (`table`) and
    /// presentation-layer (`page`) coupling smells with low false-positive
    /// risk are encoded, so the defaults stay quiet on idiomatic AL. Projects
    /// can add regex-backed naming and dependency conventions explicitly.
    pub fn builtin_rules() -> Vec<ArchRule> {
        vec![
            // Data layer must not drive the UI: opening a page from a table
            // couples storage to presentation and breaks headless execution
            // (background sessions, web services, upgrade codeunits).
            ArchRule {
                id: "BUILTIN-TABLE-NO-PAGE-RUN".to_string(),
                description: "Tables must not open pages (keep the data layer UI-free)".to_string(),
                kind: ArchRuleKind::ForbiddenPattern,
                pattern: "table".to_string(),
                values: vec!["Page.Run".to_string(), "Page.RunModal".to_string()],
                regex: false,
            },
            // Interactive dialogs raised from a table trigger surface during
            // background / API / upgrade execution where no user can answer
            // them, hanging or erroring the session.
            ArchRule {
                id: "BUILTIN-TABLE-NO-DIALOG".to_string(),
                description: "Tables must not raise interactive UI dialogs".to_string(),
                kind: ArchRuleKind::ForbiddenPattern,
                pattern: "table".to_string(),
                values: vec![
                    "Message(".to_string(),
                    "Confirm(".to_string(),
                    "StrMenu(".to_string(),
                ],
                regex: false,
            },
            // An explicit Commit from a table trigger fragments the caller's
            // transaction and can leave partially-applied writes after a
            // rollback further up the call stack.
            ArchRule {
                id: "BUILTIN-TABLE-NO-COMMIT".to_string(),
                description: "Tables must not issue an explicit Commit".to_string(),
                kind: ArchRuleKind::ForbiddenPattern,
                pattern: "table".to_string(),
                values: vec!["Commit(".to_string()],
                regex: false,
            },
            // Presentation layer must not own persistence: direct create /
            // delete / bulk writes belong in a codeunit so the logic is
            // reusable and testable without the UI.
            ArchRule {
                id: PAGE_NO_DB_WRITE_RULE.to_string(),
                description: "Pages must not perform direct database writes".to_string(),
                kind: ArchRuleKind::ForbiddenPattern,
                pattern: "page".to_string(),
                values: vec![
                    ".Insert(".to_string(),
                    ".Delete(".to_string(),
                    ".ModifyAll(".to_string(),
                    ".DeleteAll(".to_string(),
                ],
                regex: false,
            },
        ]
    }
}

/// Id of the built-in rule that keeps database writes out of pages.
const PAGE_NO_DB_WRITE_RULE: &str = "BUILTIN-PAGE-NO-DB-WRITE";

pub fn arch_lint(
    workspace: &Workspace,
    config: &ArchConfig,
) -> Result<Vec<ArchViolation>, super::WorkspaceQueryError> {
    arch_lint_in(workspace, config, None)
}

/// [`arch_lint`] over `only`, when given. Each rule reads one object, so the
/// violations of a file do not depend on the other files.
pub(crate) fn arch_lint_in(
    workspace: &Workspace,
    config: &ArchConfig,
    only: Option<&std::path::Path>,
) -> Result<Vec<ArchViolation>, super::WorkspaceQueryError> {
    let mut facts = super::native_facts::facts(workspace);
    if let Some(error) = facts.error.take() {
        return Err(error.into());
    }
    let files: Vec<(
        al_workspace::IndexedFile,
        std::sync::Arc<super::native_facts::FileFacts>,
    )> = facts
        .files
        .iter()
        .filter(|(path, file)| file.objects.is_some() && only.is_none_or(|only| *path == only))
        .map(|(path, file)| {
            (
                al_workspace::IndexedFile {
                    path: path.clone(),
                    entry: std::sync::Arc::clone(file.entry()),
                    objects: Vec::new(),
                },
                std::sync::Arc::clone(file),
            )
        })
        .collect();
    let (indexed, file_facts): (Vec<_>, Vec<_>) = files.into_iter().unzip();
    let check = |at: usize| {
        super::pass_rows::note(workspace, super::pass_rows::Work::Arch, 1);
        Ok::<_, std::convert::Infallible>(file_violations(
            &indexed[at].path,
            &file_facts[at],
            config,
        ))
    };
    // A file's violations read its text and tree and the declarations read
    // from them, which the per file key holds, and the rules, which the
    // inputs key holds.
    let found = match only {
        Some(_) => (0..indexed.len())
            .map(|at| check(at).map(std::sync::Arc::new))
            .collect(),
        None => {
            let mut at = 0;
            super::pass_rows::per_file(
                &super::diagnostics::native_pass_cache(workspace).arch,
                format!("{:?}", config.rules),
                &indexed,
                |file| {
                    while indexed[at].path != file.path {
                        at += 1;
                    }
                    check(at)
                },
            )
        }
    };
    let found: Vec<_> = found.unwrap_or_else(|never| match never {});
    Ok(found.iter().flat_map(|file| file.iter().cloned()).collect())
}

/// The violations of the objects of the file at `path`, in declaration
/// order.
fn file_violations(
    path: &std::path::Path,
    file: &super::native_facts::FileFacts,
    config: &ArchConfig,
) -> Vec<ArchViolation> {
    let mut violations = Vec::new();
    let Some(objects) = &file.objects else {
        return violations;
    };
    let builtin = ArchConfig::builtin_rules();
    let (text, tree) = (file.text(), file.tree());
    let file_path = path.to_string_lossy().to_string();
    let resolver = al_syntax::TypeResolver::new(tree, text);
    // Per object declaration, not per file: a file may hold several
    // objects, and reading the kind, name and ID from the first one put
    // every violation under that object and skipped the rules that only
    // apply to the later objects' kinds.
    for object in objects {
        let node = object.node(tree);
        let obj_kind_lower = object.info.kind.to_lowercase();
        // Disabled `#if` branches are blanked so a rule never matches code the build drops.
        let object_text = al_syntax::lint::text_without_inactive_code(node, text);
        for (rule, from_builtin) in config
            .rules
            .iter()
            .map(|rule| (rule, false))
            .chain(builtin.iter().map(|rule| (rule, true)))
        {
            apply_rule(
                &file_path,
                text,
                &object_text,
                object.first_line(),
                node,
                &object.info,
                &obj_kind_lower,
                rule,
                from_builtin,
                &resolver,
                &mut violations,
            );
        }
    }
    violations
}

/// Whether a rule scoped by `rule_pattern` applies to an object of kind
/// `obj_kind_lower`.
///
/// An empty pattern matches every object kind. A non-empty pattern is matched
/// **exactly** (case-insensitively) against the object kind keyword — AL object
/// types are atomic keywords (`codeunit`, `page`, `table`, …), so a substring
/// match would let a pattern like `"code"` incorrectly target `codeunit`. Use
/// the exact keyword to scope a rule to a single object type.
fn applies_to_kind(rule_pattern: &str, obj_kind_lower: &str) -> bool {
    rule_pattern.is_empty() || obj_kind_lower == rule_pattern.to_lowercase()
}

/// True when `needle` occurs in `haystack` without an identifier character
/// joined to either end, so `message(` does not match inside `logmessage(`.
/// An end of `needle` that is not an identifier character needs no boundary.
fn contains_on_identifier_boundary(haystack: &str, needle: &str) -> bool {
    identifier_boundary_offsets(haystack, needle)
        .next()
        .is_some()
}

/// Byte offsets in `haystack` where `needle` occurs on an identifier boundary,
/// as `contains_on_identifier_boundary` defines it. An empty needle has none.
fn identifier_boundary_offsets<'a>(
    haystack: &'a str,
    needle: &'a str,
) -> impl Iterator<Item = usize> + 'a {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let needs_start = needle.chars().next().is_some_and(is_ident);
    let needs_end = needle.chars().next_back().is_some_and(is_ident);
    haystack
        .match_indices(needle)
        .map(|(at, _)| at)
        .filter(move |&at| {
            let before_ok =
                !needs_start || !haystack[..at].chars().next_back().is_some_and(is_ident);
            let after_ok = !needs_end
                || !haystack[at + needle.len()..]
                    .chars()
                    .next()
                    .is_some_and(is_ident);
            !needle.is_empty() && before_ok && after_ok
        })
}

/// Whether the match of a page write pattern at byte `at` of `code` is a write
/// the built-in page rule does not report. `code` is one masked line of the
/// file at zero-based row `row`.
///
/// Skipped: the receiver resolves to a `temporary` declaration. On a page whose
/// `SourceTableTemporary` is true, also a `Rec` or `xRec` receiver, or no
/// receiver on this line. A chained receiver such as `GetRec()` resolves to no
/// name, so it is reported. Standard routes checked: `TypeResolver::is_temporary`
/// covers the declaration check, and no standard object decides whether a page
/// write is allowed.
fn page_write_is_skipped(
    code: &str,
    at: usize,
    row: usize,
    file_text: &str,
    resolver: &al_syntax::TypeResolver<'_>,
    source_table_temporary: bool,
) -> bool {
    let before = code[..at].trim_end();
    let receiver = receiver_span(before);
    let name = al_syntax::clean_identifier(receiver);
    if !name.is_empty() {
        let file_line = file_text.lines().nth(row).unwrap_or("");
        let start = before.len() - receiver.len();
        let pos = al_syntax::SyntaxPosition {
            line: row as u32,
            character: al_syntax::byte_col_to_utf16_col(file_line, start),
        };
        if resolver
            .resolve_type(&name, pos)
            .is_some_and(|decl| resolver.is_temporary(&decl))
        {
            return true;
        }
    }
    source_table_temporary
        && (before.is_empty()
            || name.eq_ignore_ascii_case("Rec")
            || name.eq_ignore_ascii_case("xRec"))
}

/// The receiver at the end of `before`, quotes included. Empty when `before`
/// ends in anything other than an identifier, such as the `)` of `GetRec()`.
fn receiver_span(before: &str) -> &str {
    if let Some(inner) = before.strip_suffix('"') {
        // A `""` pair is an escaped quote inside the name, not the opening quote.
        let mut open = inner.rfind('"');
        while let Some(at) = open.filter(|&at| at > 0 && inner.as_bytes()[at - 1] == b'"') {
            open = inner[..at - 1].rfind('"');
        }
        return open.map_or("", |at| &before[at..]);
    }
    let start = before
        .char_indices()
        .rev()
        .take_while(|&(_, c)| c.is_alphanumeric() || c == '_')
        .last()
        .map_or(before.len(), |(at, _)| at);
    &before[start..]
}

/// Whether the object is a page whose `SourceTableTemporary` property is `true`.
fn page_source_table_temporary(object_node: tree_sitter::Node<'_>, text: &str) -> bool {
    let Some(body) = object_node.child_by_field_name("body") else {
        return false;
    };
    let bytes = text.as_bytes();
    let mut cursor = body.walk();
    let property = body
        .children(&mut cursor)
        .filter(|child| child.kind() == "property_assignment")
        .find(|child| {
            child
                .child_by_field_name("name")
                .and_then(|name| name.utf8_text(bytes).ok())
                .is_some_and(|name| name.eq_ignore_ascii_case("SourceTableTemporary"))
        });
    let value = property
        .and_then(|child| child.child_by_field_name("value"))
        .and_then(|value| value.utf8_text(bytes).ok());
    value.is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
}

fn legacy_naming_regex(pattern: &str) -> String {
    if pattern == "[A-Z]" {
        "^[A-Z]".to_string()
    } else {
        pattern.to_string()
    }
}

/// `object_text` is this object's own source and `first_line` the zero-based
/// line it starts on in the file, so a line counted within `object_text` maps
/// back. Node-based checks still read `file_text`, because the node's byte
/// offsets are offsets into the whole file.
// The file, the object and the rule each vary per call, and the one caller
// already holds all of them as locals.
#[allow(clippy::too_many_arguments)]
fn apply_rule(
    file_path: &str,
    file_text: &str,
    object_text: &str,
    first_line: u32,
    object: tree_sitter::Node<'_>,
    obj_info: &al_syntax::ObjectInfo,
    obj_kind_lower: &str,
    rule: &ArchRule,
    from_builtin: bool,
    resolver: &al_syntax::TypeResolver<'_>,
    violations: &mut Vec<ArchViolation>,
) {
    if !applies_to_kind(&rule.pattern, obj_kind_lower) {
        return;
    }

    match rule.kind {
        ArchRuleKind::NamingConvention => {
            if let Some(name_pattern) = rule.values.first() {
                let effective = legacy_naming_regex(name_pattern);
                // `validate` rejects an unusable pattern, but the fields are
                // public, so a rule built in code can still carry one. Skip it
                // rather than take the whole lint down.
                let Ok(regex) = Regex::new(&effective) else {
                    return;
                };
                if !regex.is_match(&obj_info.name) {
                    violations.push(ArchViolation {
                        rule_id: rule.id.clone(),
                        message: format!(
                            "{}: '{}' does not match naming pattern '{}'",
                            rule.description, obj_info.name, name_pattern
                        ),
                        object: obj_info.name.clone(),
                        file: file_path.to_string(),
                        line: first_line + 1,
                    });
                }
            }
        }
        ArchRuleKind::ForbiddenPattern => {
            for forbidden in &rule.values {
                // Find the first line that actually contains the pattern so
                // editor jump-to-diagnostic lands somewhere useful, instead
                // of always reporting line: Some(1).
                let regex = match rule.regex.then(|| Regex::new(forbidden)) {
                    Some(Ok(regex)) => Some(regex),
                    Some(Err(_)) => continue,
                    None => None,
                };
                let forbidden_lower = (!rule.regex).then(|| forbidden.to_lowercase());
                let needle = forbidden_lower.as_deref().unwrap_or_default();
                // Only the built-in page rule skips some matches. Its pattern
                // is plain text, so the regex branch never applies to it.
                let page_write_rule =
                    from_builtin && rule.id == PAGE_NO_DB_WRITE_RULE && !rule.regex;
                let source_table_temporary =
                    page_write_rule && page_source_table_temporary(object, file_text);
                // Comments and single-quoted strings are blanked out first, so
                // a commented call or a message text does not match.
                let mut in_block_comment = false;
                let line_no = object_text.lines().enumerate().find_map(|(idx, line)| {
                    let (code, still_in_block_comment) =
                        al_syntax::lint::mask_non_code_keep_quoted_identifiers(
                            line,
                            in_block_comment,
                        );
                    in_block_comment = still_in_block_comment;
                    let matches = match regex.as_ref() {
                        Some(regex) => regex.is_match(&code),
                        // ASCII lowering keeps each offset equal to its offset in `code`.
                        None if page_write_rule => {
                            let row = first_line as usize + idx;
                            let lower = code.to_ascii_lowercase();
                            let mut offsets = identifier_boundary_offsets(&lower, needle);
                            offsets.any(|at| {
                                !page_write_is_skipped(
                                    &code,
                                    at,
                                    row,
                                    file_text,
                                    resolver,
                                    source_table_temporary,
                                )
                            })
                        }
                        None => contains_on_identifier_boundary(&code.to_lowercase(), needle),
                    };
                    matches.then_some(first_line + idx as u32 + 1)
                });
                if let Some(line) = line_no {
                    violations.push(ArchViolation {
                        rule_id: rule.id.clone(),
                        message: format!(
                            "{}: '{}' contains forbidden pattern '{}'",
                            rule.description, obj_info.name, forbidden
                        ),
                        object: obj_info.name.clone(),
                        file: file_path.to_string(),
                        line,
                    });
                }
            }
        }
        ArchRuleKind::RequiredProperty => {
            if let (Some(id), Some(range)) = (obj_info.id, rule.values.first()) {
                // Only a single `LO-HI` range is supported. Reject anything
                // with zero or multiple dashes (e.g. `"100-200-300"`) rather
                // than silently parsing `LO` and falling back to u32::MAX for
                // the upper bound, which would let out-of-range IDs slip past.
                if let Some((lo, hi)) = range.split_once('-') {
                    let (Ok(lo), Ok(hi)) = (lo.parse::<u32>(), hi.parse::<u32>()) else {
                        return;
                    };
                    if !(lo..=hi).contains(&(id as u32)) {
                        violations.push(ArchViolation {
                            rule_id: rule.id.clone(),
                            message: format!(
                                "{}: ID {} outside allowed range {}",
                                rule.description, id, range
                            ),
                            object: obj_info.name.clone(),
                            file: file_path.to_string(),
                            line: first_line + 1,
                        });
                    }
                }
            }
        }
        ArchRuleKind::MaxComplexity => {
            let Some(Ok(max)) = rule.values.first().map(|value| value.parse::<u32>()) else {
                return;
            };
            let metrics = al_syntax::complexity::compute_complexity_under(object, file_text);
            for m in &metrics {
                if m.cyclomatic > max {
                    violations.push(ArchViolation {
                        rule_id: rule.id.clone(),
                        message: format!(
                            "{}: '{}' complexity {} > {}",
                            rule.description, m.name, m.cyclomatic, max
                        ),
                        object: obj_info.name.clone(),
                        file: file_path.to_string(),
                        line: m.line,
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_workspace::Workspace;
    use std::path::PathBuf;

    fn workspace_with(files: Vec<(&str, &str)>) -> Workspace {
        let ws = Workspace::new();
        for (name, content) in files {
            ws.file_index
                .add_file(PathBuf::from(name), content.to_string());
        }
        ws
    }

    /// `ArchConfig` is public and derives `Deserialize`, so a config could
    /// reach `arch_lint` without `from_json`'s validation. The `expect`s that
    /// relied on it then panicked on the next lint.
    #[test]
    fn deserializing_an_arch_config_runs_the_same_validation_as_from_json() {
        let json = r#"{"rules":[{"id":"x","description":"d","kind":"maxComplexity"}]}"#;
        let error = serde_json::from_str::<ArchConfig>(json)
            .expect_err("a rule with no threshold must not deserialize");
        assert!(error.to_string().contains("threshold"), "got: {}", error);
        assert!(ArchConfig::from_json(json).is_err());
    }

    /// A file may declare several objects. A rule scoped to a kind has to see
    /// the kind of each object, and a violation has to name the object it is
    /// in, at the line it is on. Reading the first declaration for the whole
    /// file did neither.
    #[test]
    fn a_violation_in_the_second_object_of_a_file_names_that_object() {
        let ws = workspace_with(vec![(
            "/src/Pair.al",
            r#"codeunit 50100 "Ship Helper"
{
    procedure DoWork()
    begin
    end;
}

page 50101 "Ship Card"
{
    PageType = Card;

    trigger OnOpenPage()
    begin
        Sleep(1000);
    end;
}"#,
        )]);
        let config = ArchConfig {
            rules: vec![ArchRule {
                id: "no-sleep".to_string(),
                description: "Pages must not sleep".to_string(),
                kind: ArchRuleKind::ForbiddenPattern,
                // Scoped to pages, so the codeunit above must not be linted.
                pattern: "page".to_string(),
                values: vec!["Sleep(".to_string()],
                regex: false,
            }],
        };

        let violations: Vec<_> = arch_lint(&ws, &config)
            .expect("lint must not fail")
            .into_iter()
            .filter(|violation| violation.rule_id == "no-sleep")
            .collect();
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert_eq!(violations[0].object, "Ship Card");
        assert_eq!(
            violations[0].line, 14,
            "the line must be the one in the file: {violations:?}"
        );
    }

    /// The fields are public, so a rule can still be built in code without
    /// values. Lint must skip it rather than take the query down.
    #[test]
    fn a_rule_built_without_values_is_skipped_rather_than_panicking() {
        let ws = workspace_with(vec![(
            "/src/Some.al",
            r#"codeunit 50100 "MyCodeunit"
{
    procedure DoWork()
    begin
        Sleep(1000);
    end;
}"#,
        )]);
        for kind in [
            ArchRuleKind::MaxComplexity,
            ArchRuleKind::NamingConvention,
            ArchRuleKind::RequiredProperty,
        ] {
            let config = ArchConfig {
                rules: vec![ArchRule {
                    id: "x".to_string(),
                    description: "d".to_string(),
                    kind: kind.clone(),
                    pattern: String::new(),
                    values: Vec::new(),
                    regex: false,
                }],
            };
            assert!(
                arch_lint(&ws, &config)
                    .expect("lint must not fail")
                    .is_empty(),
                "{kind:?} with no values must be skipped"
            );
        }
    }

    /// A value that is not a usable regex or number must be skipped too.
    #[test]
    fn a_rule_with_an_unusable_value_is_skipped_rather_than_panicking() {
        let ws = workspace_with(vec![(
            "/src/Some.al",
            r#"codeunit 50100 "MyCodeunit"
{
    procedure DoWork()
    begin
        Sleep(1000);
    end;
}"#,
        )]);
        for (kind, value) in [
            (ArchRuleKind::MaxComplexity, "not-a-number"),
            (ArchRuleKind::NamingConvention, "[unclosed"),
            (ArchRuleKind::RequiredProperty, "lo-hi"),
        ] {
            let config = ArchConfig {
                rules: vec![ArchRule {
                    id: "x".to_string(),
                    description: "d".to_string(),
                    kind: kind.clone(),
                    pattern: String::new(),
                    values: vec![value.to_string()],
                    regex: false,
                }],
            };
            assert!(
                arch_lint(&ws, &config)
                    .expect("lint must not fail")
                    .is_empty(),
                "{kind:?} with value {value:?} must be skipped"
            );
        }
    }

    #[test]
    fn forbidden_pattern_detects_sleep() {
        let ws = workspace_with(vec![(
            "/src/Bad.al",
            r#"codeunit 50100 "MyCodeunit"
{
    procedure DoWork()
    begin
        Sleep(1000);
    end;
}"#,
        )]);

        let config = ArchConfig {
            rules: vec![ArchRule {
                id: "ARCH-TEST-001".to_string(),
                description: "Do not use Sleep".to_string(),
                kind: ArchRuleKind::ForbiddenPattern,
                pattern: "codeunit".to_string(),
                values: vec!["Sleep(1000)".to_string()],
                regex: false,
            }],
        };

        let v = arch_lint(&ws, &config).unwrap();
        assert!(
            v.iter().any(|x| x.rule_id == "ARCH-TEST-001"),
            "Should detect Sleep: {:?}",
            v
        );
    }

    #[test]
    fn forbidden_pattern_regex_supports_alternation_and_reports_source_line() {
        let ws = workspace_with(vec![(
            "/src/Layering.al",
            r#"table 50100 "Layering"
{
    procedure BreakBoundary()
    begin
        Codeunit::"Customer Management".Run();
    end;
}"#,
        )]);
        let config = ArchConfig::from_json(
            r#"{"rules":[{"id":"ARCH-REGEX","description":"No management dependency","kind":"forbiddenPattern","pattern":"table","values":["Codeunit::\"[^\"]*(Mgt|Management)\""],"regex":true}]}"#,
        )
        .expect("valid forbidden regex");
        let violations = arch_lint(&ws, &config).unwrap();
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].rule_id, "ARCH-REGEX");
        assert_eq!(violations[0].line, 5);

        assert!(
            ArchConfig::from_json(
                r#"{"rules":[{"id":"BAD","description":"bad regex","kind":"forbiddenPattern","values":["("],"regex":true}]}"#
            )
            .is_err(),
            "invalid forbidden regex must fail configuration loading"
        );
    }

    #[test]
    fn empty_workspace_no_violations() {
        let v = arch_lint(&Workspace::new(), &ArchConfig::default()).unwrap();
        assert!(v.is_empty());
    }

    #[test]
    fn arch_config_from_json() {
        let json = r#"{"rules":[{"id":"X","description":"Test","kind":"namingConvention","pattern":"codeunit","values":["[A-Z]"]}]}"#;
        let cfg = ArchConfig::from_json(json).unwrap();
        assert_eq!(cfg.rules.len(), 1);
    }

    #[test]
    fn naming_convention_accepts_regex_and_preserves_legacy_uppercase_rule() {
        let ws = workspace_with(vec![
            ("/src/lowercase.al", "codeunit 50100 lowercase\n{\n}\n"),
            (
                "/src/Prefix.al",
                "codeunit 50101 \"Sales Processor\"\n{\n}\n",
            ),
        ]);

        let legacy = ArchConfig {
            rules: vec![ArchRule {
                id: "N2".to_string(),
                description: "must start uppercase".to_string(),
                kind: ArchRuleKind::NamingConvention,
                pattern: String::new(),
                values: vec!["[A-Z]".to_string()],
                regex: false,
            }],
        };
        let violations = arch_lint(&ws, &legacy).unwrap();
        assert!(
            violations
                .iter()
                .any(|violation| violation.object == "lowercase"),
            "Legacy [A-Z] pattern must flag a lowercase object name"
        );

        let regex = ArchConfig::from_json(
            r#"{"rules":[{"id":"N3","description":"Sales prefix","kind":"namingConvention","values":["^Sales (Processor|Service)$"]}]}"#,
        )
        .expect("valid naming regex");
        let violations = arch_lint(&ws, &regex).unwrap();
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].object, "lowercase");

        assert!(
            ArchConfig::from_json(
                r#"{"rules":[{"id":"N4","description":"invalid","kind":"namingConvention","values":["["]}]}"#
            )
            .is_err(),
            "invalid naming regex must fail configuration loading"
        );
    }

    #[test]
    fn applies_to_kind_is_exact_match_not_substring() {
        let ws = workspace_with(vec![(
            "/src/Bad.al",
            r#"codeunit 50100 "MyCodeunit"
{
    procedure DoWork()
    begin
        Sleep(1000);
    end;
}"#,
        )]);

        // Substring of the real kind ("code" ⊂ "codeunit") must NOT match.
        let substring_pattern = ArchConfig {
            rules: vec![ArchRule {
                id: "ARCH-SUB".to_string(),
                description: "No Sleep".to_string(),
                kind: ArchRuleKind::ForbiddenPattern,
                pattern: "code".to_string(),
                values: vec!["Sleep(1000)".to_string()],
                regex: false,
            }],
        };
        assert!(
            arch_lint(&ws, &substring_pattern).unwrap().is_empty(),
            "Substring pattern 'code' must NOT match object kind 'codeunit'"
        );

        let exact_pattern = ArchConfig {
            rules: vec![ArchRule {
                id: "ARCH-EXACT".to_string(),
                description: "No Sleep".to_string(),
                kind: ArchRuleKind::ForbiddenPattern,
                pattern: "codeunit".to_string(),
                values: vec!["Sleep(1000)".to_string()],
                regex: false,
            }],
        };
        assert!(
            arch_lint(&ws, &exact_pattern)
                .unwrap()
                .iter()
                .any(|v| v.rule_id == "ARCH-EXACT"),
            "Exact pattern 'codeunit' must match object kind 'codeunit'"
        );
    }

    fn required_property_rule(range: &str) -> ArchConfig {
        ArchConfig {
            rules: vec![ArchRule {
                id: "ARCH-RANGE".to_string(),
                description: "ID must be in range".to_string(),
                kind: ArchRuleKind::RequiredProperty,
                pattern: String::new(),
                values: vec![range.to_string()],
                regex: false,
            }],
        }
    }

    #[test]
    fn required_property_id_within_range_no_violation() {
        let ws = workspace_with(vec![(
            "/src/InRange.al",
            "codeunit 50100 \"InRange\"\n{\n}\n",
        )]);
        let v = arch_lint(&ws, &required_property_rule("50000-50100")).unwrap();
        assert!(
            v.is_empty(),
            "ID 50100 inside 50000-50100 must not violate: {v:?}"
        );
    }

    #[test]
    fn required_property_id_outside_range_violation() {
        let ws = workspace_with(vec![(
            "/src/OutOfRange.al",
            "codeunit 50500 \"OutOfRange\"\n{\n}\n",
        )]);
        let v = arch_lint(&ws, &required_property_rule("50000-50100")).unwrap();
        assert_eq!(v.len(), 1, "ID 50500 outside 50000-50100 must violate");
        assert_eq!(v[0].rule_id, "ARCH-RANGE");
        assert!(v[0].message.contains("50500"));
    }

    #[test]
    fn required_property_no_id_no_violation() {
        // An object without a numeric ID (e.g. an interface) has obj_info.id
        // == None, so the rule cannot fire.
        let ws = workspace_with(vec![("/src/NoId.al", "interface \"IFoo\"\n{\n}\n")]);
        let v = arch_lint(&ws, &required_property_rule("50000-50100")).unwrap();
        assert!(v.is_empty(), "Object without ID must not violate: {v:?}");
    }

    #[test]
    fn required_property_malformed_range_is_rejected() {
        for range in ["50000-50100-50200", "50000", "word-50100"] {
            let json = format!(
                r#"{{"rules":[{{"id":"R","description":"range","kind":"requiredProperty","values":["{range}"]}}]}}"#
            );
            assert!(ArchConfig::from_json(&json).is_err(), "accepted {range}");
        }
    }

    fn max_complexity_rule(threshold: &str) -> ArchConfig {
        ArchConfig {
            rules: vec![ArchRule {
                id: "ARCH-CX".to_string(),
                description: "Too complex".to_string(),
                kind: ArchRuleKind::MaxComplexity,
                pattern: String::new(),
                values: vec![threshold.to_string()],
                regex: false,
            }],
        }
    }

    #[test]
    fn max_complexity_below_threshold_no_violation() {
        let ws = workspace_with(vec![(
            "/src/Simple.al",
            r#"codeunit 50100 "Simple"
{
    procedure DoWork()
    begin
        Message('hi');
    end;
}"#,
        )]);
        let v = arch_lint(&ws, &max_complexity_rule("10")).unwrap();
        assert!(
            v.is_empty(),
            "Straight-line procedure must not violate: {v:?}"
        );
    }

    #[test]
    fn max_complexity_exceeds_threshold_violation() {
        // A procedure with several decision points easily exceeds a low
        // threshold of 1. Use a threshold of 1 so any branch triggers it.
        let ws = workspace_with(vec![(
            "/src/Complex.al",
            r#"codeunit 50100 "Complex"
{
    procedure DoWork(x: Integer)
    begin
        if x > 0 then
            Message('pos')
        else
            Message('neg');
        if x > 10 then
            Message('big');
    end;
}"#,
        )]);
        let v = arch_lint(&ws, &max_complexity_rule("1")).unwrap();
        assert!(
            v.iter().any(|x| x.rule_id == "ARCH-CX"),
            "Branching procedure must exceed threshold 1: {v:?}"
        );
        // The violation line must point at the procedure, not always line 1.
        assert!(v[0].line >= 1);
    }

    #[test]
    fn invalid_complexity_threshold_is_rejected() {
        for threshold in ["not-a-number", "0"] {
            let json = format!(
                r#"{{"rules":[{{"id":"CX","description":"complexity","kind":"maxComplexity","values":["{threshold}"]}}]}}"#
            );
            assert!(
                ArchConfig::from_json(&json).is_err(),
                "accepted {threshold}"
            );
        }
    }

    // ----- Built-in rules (ArchConfig::builtin_rules) -------------------------
    //
    // These run against `ArchConfig::default()` (an empty user config) so only
    // the built-in set is exercised, and they use `table` / `page` objects so
    // they never collide with the codeunit/interface fixtures above.

    #[test]
    fn builtin_rules_are_nonempty_with_unique_ids() {
        let rules = ArchConfig::builtin_rules();
        assert!(
            rules.len() >= 3,
            "builtin_rules() should ship a useful default set, got {}",
            rules.len()
        );
        let mut ids: Vec<&str> = rules.iter().map(|r| r.id.as_str()).collect();
        ids.sort_unstable();
        let unique = {
            let mut u = ids.clone();
            u.dedup();
            u.len()
        };
        assert_eq!(
            unique,
            ids.len(),
            "builtin rule IDs must be unique: {ids:?}"
        );
    }

    #[test]
    fn builtin_table_must_not_open_page() {
        let ws = workspace_with(vec![(
            "/src/Order.al",
            r#"table 50100 "Order"
{
    fields { field(1; "No."; Code[20]) { } }
    trigger OnInsert()
    begin
        Page.Run(Page::"Order List");
    end;
}"#,
        )]);
        let v = arch_lint(&ws, &ArchConfig::default()).unwrap();
        assert!(
            v.iter().any(|x| x.rule_id == "BUILTIN-TABLE-NO-PAGE-RUN"),
            "Table running a page must be flagged: {v:?}"
        );
    }

    #[test]
    fn inactive_branch_is_not_matched() {
        let ws = workspace_with(vec![(
            "/src/Order.al",
            r#"table 50100 "Order"
{
    fields { field(1; "No."; Code[20]) { } }
    trigger OnInsert()
    begin
#if NOTDEFINED
        Page.Run(Page::"Order List");
#endif
    end;
}"#,
        )]);
        let v = arch_lint(&ws, &ArchConfig::default()).unwrap();
        assert!(
            !v.iter().any(|x| x.rule_id == "BUILTIN-TABLE-NO-PAGE-RUN"),
            "a Page.Run in a disabled branch is not built: {v:?}"
        );
    }

    #[test]
    fn builtin_table_must_not_show_dialog() {
        let ws = workspace_with(vec![(
            "/src/Customer.al",
            r#"table 50101 "Customer"
{
    fields { field(1; "No."; Code[20]) { } }
    trigger OnInsert()
    begin
        Message('inserted');
    end;
}"#,
        )]);
        let v = arch_lint(&ws, &ArchConfig::default()).unwrap();
        assert!(
            v.iter().any(|x| x.rule_id == "BUILTIN-TABLE-NO-DIALOG"),
            "Table raising a Message dialog must be flagged: {v:?}"
        );
    }

    #[test]
    fn builtin_table_must_not_commit() {
        let ws = workspace_with(vec![(
            "/src/Ledger.al",
            r#"table 50102 "Ledger Entry"
{
    fields { field(1; "Entry No."; Integer) { } }
    trigger OnInsert()
    begin
        Commit();
    end;
}"#,
        )]);
        let v = arch_lint(&ws, &ArchConfig::default()).unwrap();
        assert!(
            v.iter().any(|x| x.rule_id == "BUILTIN-TABLE-NO-COMMIT"),
            "Table issuing an explicit Commit must be flagged: {v:?}"
        );
    }

    #[test]
    fn builtin_page_must_not_write_database() {
        let ws = workspace_with(vec![(
            "/src/OrderCard.al",
            r#"page 50100 "Order Card"
{
    PageType = Card;
    SourceTable = "Order";
    actions
    {
        area(Processing)
        {
            action(Create)
            {
                trigger OnAction()
                begin
                    Rec.Insert();
                end;
            }
        }
    }
}"#,
        )]);
        let v = arch_lint(&ws, &ArchConfig::default()).unwrap();
        assert!(
            v.iter().any(|x| x.rule_id == "BUILTIN-PAGE-NO-DB-WRITE"),
            "Page performing a direct Insert must be flagged: {v:?}"
        );
    }

    #[test]
    fn temporary_record_insert_on_page_is_allowed() {
        let ws = workspace_with(vec![(
            "/src/TempCard.al",
            r#"page 50100 "Temp Card"
{
    PageType = Card;
    SourceTable = "Order";
    var
        TempRec: Record "Order" temporary;
    actions
    {
        area(Processing)
        {
            action(Create)
            {
                trigger OnAction()
                var
                    LocalTemp: Record "Order" temporary;
                begin
                    TempRec.Insert();
                    LocalTemp.Insert();
                end;
            }
        }
    }
}"#,
        )]);
        let v = arch_lint(&ws, &ArchConfig::default()).unwrap();
        assert!(
            !v.iter().any(|x| x.rule_id == "BUILTIN-PAGE-NO-DB-WRITE"),
            "Inserts into temporary records must not be flagged: {v:?}"
        );
    }

    #[test]
    fn source_table_temporary_page_rec_insert_is_allowed() {
        let source = r#"page 50100 "Buffer List"
{
    PageType = List;
    SourceTable = "Order";
    SourceTableTemporary = true;
    actions
    {
        area(Processing)
        {
            action(Create)
            {
                trigger OnAction()
                begin
                    Rec.Insert();
                    xRec.Delete();
                end;
            }
        }
    }
}"#;
        let ws = workspace_with(vec![("/src/BufferList.al", source)]);
        let v = arch_lint(&ws, &ArchConfig::default()).unwrap();
        assert!(
            !v.iter().any(|x| x.rule_id == "BUILTIN-PAGE-NO-DB-WRITE"),
            "Rec and xRec writes on a SourceTableTemporary page must not be flagged: {v:?}"
        );

        // Same page without the property: the writes are real and must be reported.
        let plain = source.replace("    SourceTableTemporary = true;\n", "");
        let ws = workspace_with(vec![("/src/BufferList.al", plain.as_str())]);
        let v = arch_lint(&ws, &ArchConfig::default()).unwrap();
        assert!(
            v.iter().any(|x| x.rule_id == "BUILTIN-PAGE-NO-DB-WRITE"),
            "Rec writes on a page without SourceTableTemporary must be flagged: {v:?}"
        );
    }

    #[test]
    fn temporary_skip_still_reports_a_later_real_write() {
        let source = r#"page 50100 "Order Card"
{
    PageType = Card;
    SourceTable = "Order";
    var
        TempRec: Record "Order" temporary;
    actions
    {
        area(Processing)
        {
            action(Create)
            {
                trigger OnAction()
                begin
                    TempRec.Insert();
                    Rec.Insert();
                end;
            }
        }
    }
}"#;
        let ws = workspace_with(vec![("/src/OrderCard.al", source)]);
        let v = arch_lint(&ws, &ArchConfig::default()).unwrap();
        let hits: Vec<_> = v
            .iter()
            .filter(|x| x.rule_id == "BUILTIN-PAGE-NO-DB-WRITE")
            .collect();
        assert_eq!(hits.len(), 1, "Expected one real write: {v:?}");
        let rec_line = source
            .lines()
            .position(|line| line.trim() == "Rec.Insert();")
            .unwrap()
            + 1;
        assert_eq!(hits[0].line, rec_line as u32, "{v:?}");
    }

    #[test]
    fn builtin_rules_quiet_on_clean_objects() {
        // A well-layered table (no UI / no Commit) and a read-only page (no
        // direct writes) must not trip any built-in rule when no user config
        // is present. A clean codeunit is included for good measure.
        let ws = workspace_with(vec![
            (
                "/src/CleanTable.al",
                r#"table 50103 "Clean Table"
{
    fields { field(1; "No."; Code[20]) { } }
}"#,
            ),
            (
                "/src/CleanPage.al",
                r#"page 50101 "Clean List"
{
    PageType = List;
    SourceTable = "Clean Table";
    layout
    {
        area(Content)
        {
            field("No."; Rec."No.") { }
        }
    }
}"#,
            ),
            (
                "/src/CleanCodeunit.al",
                r#"codeunit 50104 "Clean Codeunit"
{
    procedure DoWork()
    begin
        Message('ok');
    end;
}"#,
            ),
        ]);
        let v = arch_lint(&ws, &ArchConfig::default()).unwrap();
        assert!(
            v.is_empty(),
            "Clean, well-layered objects must not trip built-in rules: {v:?}"
        );
    }

    fn dialog_rule_hits(body: &str) -> usize {
        let ws = workspace_with(vec![(
            "/src/Customer.al",
            &format!(
                "table 50101 \"Customer\"\n{{\n    fields {{ field(1; \"No.\"; Code[20]) {{ }} }}\n    trigger OnInsert()\n    begin\n{body}\n    end;\n}}"
            ),
        )]);
        arch_lint(&ws, &ArchConfig::default())
            .unwrap()
            .iter()
            .filter(|x| x.rule_id == "BUILTIN-TABLE-NO-DIALOG")
            .count()
    }

    #[test]
    fn log_message_is_not_message() {
        assert_eq!(dialog_rule_hits("        LogMessage('inserted');"), 0);
        assert_eq!(dialog_rule_hits("        Message('inserted');"), 1);
    }

    #[test]
    fn commented_call_is_ignored() {
        assert_eq!(dialog_rule_hits("        // Message('inserted');"), 0);
        assert_eq!(dialog_rule_hits("        /* Message('inserted'); */"), 0);
        assert_eq!(dialog_rule_hits("        Error('Message(');"), 0);
    }
}
