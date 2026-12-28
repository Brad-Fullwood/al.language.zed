//! Profiler hints query.
//!
//! Parses `.alcpuprofile` data (Chrome-format JSON) and maps hotspots back
//! to AL source locations so that al-lsp can publish them as LSP inlay hints.
//!
//! ## Input format
//! `.alcpuprofile` is a Chrome DevTools CPU profile:
//! ```json
//! {
//!   "nodes": [
//!     {
//!       "id": 1,
//!       "callFrame": {
//!         "functionName": "ProcessRecord",
//!         "url": "file:///work/app/src/MyCodeunit.al",
//!         "lineNumber": 10
//!       },
//!       "hitCount": 42,
//!       "children": [2, 3]
//!     }
//!   ],
//!   "startTime": 1000000,
//!   "endTime": 3000000
//! }
//! ```
//!
//! ## Output
//! Each `ProfilerHint` includes timing data and—when found—the file path and
//! line number of the procedure in the workspace.
//!
//! ## Correctness rules (spec)
//! - Must not show hints on wrong lines
//! - Must not persist after clearing (clearing is handled by al-lsp, not here)
//! - Hints on a procedure's signature line, not body line

use al_syntax::IdentifierText;
use al_types::profile_timing::TimingSource;
use std::collections::HashMap;
use url::Url;

use crate::queries::code_lens::CodeLensEntry;
use crate::queries::Range;
use al_workspace::Workspace;

#[derive(Debug, thiserror::Error)]
pub enum ProfilerHintError {
    #[error("invalid profiler hotspot: {reason}")]
    InvalidHotspot { reason: String },
    #[error(transparent)]
    IncompleteWorkspace(#[from] super::WorkspaceQueryError),
    #[error("cannot read profile file '{path}': {source}")]
    ReadProfile {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("profile file is not valid UTF-8: {0}")]
    ProfileNotUtf8(#[from] std::string::FromUtf8Error),
    #[error("profile JSON parse error: {0}")]
    ProfileJson(#[from] serde_json::Error),
    #[error("this is not a readable CPU profile: {0}")]
    NotAProfile(String),
    #[error("{0}")]
    EmptyProfile(&'static str),
}

// The profiler data model lives in the T0 `al-types` crate; the parsing
// and hint-rendering logic below stays here.
pub use al_types::{ProfilerHint, ProfilerSession};

/// Parse a `.alcpuprofile` JSON document into a list of hotspot nodes.
///
/// Times come from `sampleExecutionTimes` (inclusive per node), with self time
/// as inclusive minus children (see `al_types::profile_timing`). Profiles
/// lacking those arrays fall back to a 1 ms-per-hit estimate. Nodes with no self time and no hits are
/// skipped, as are internal nodes (`(root)`, `(idle)`, `(garbage collector)`,
/// `(program)`).
pub fn parse_profile(profile_json: &str) -> Result<Vec<ProfilerHint>, ProfilerHintError> {
    read_hints(profile_json, None)
}

fn read_hints(
    profile_json: &str,
    workspace: Option<&Workspace>,
) -> Result<Vec<ProfilerHint>, ProfilerHintError> {
    let json: serde_json::Value = serde_json::from_str(profile_json)?;

    let reading =
        al_types::profile_timing::read_profile(&json).map_err(ProfilerHintError::NotAProfile)?;
    let nodes = json
        .get("nodes")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ProfilerHintError::EmptyProfile(reading.message()))?;
    let estimated = reading.timing == Some(TimingSource::HitCount);

    let times = al_types::profile_timing::node_times(&json, nodes);

    let mut hints = Vec::new();
    let mut definitions = Vec::new();
    for node_val in nodes {
        let hit_count = node_val
            .get("hitCount")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let node_id = node_val.get("id").and_then(|v| v.as_u64());

        let time = node_id.and_then(|id| times.get(&id).copied());
        let self_time_ms = time.map_or(0.0, |t| t.self_ms);

        // Skip nodes that contributed neither time nor a hit. When the profile
        // has no samples/timeDeltas this reduces to the legacy `hitCount == 0`
        // skip (since self_time then mirrors hit_count).
        if hit_count == 0 && self_time_ms == 0.0 {
            continue;
        }
        let cf = node_val.get("callFrame");
        let function_name = cf
            .and_then(|c| c.get("functionName"))
            .and_then(|v| v.as_str())
            .unwrap_or("(unknown)")
            .to_string();

        if matches!(
            function_name.as_str(),
            "(root)" | "(idle)" | "(garbage collector)" | "(program)" | ""
        ) {
            continue;
        }

        let url = cf
            .and_then(|c| c.get("url"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        if workspace.is_some() {
            definitions.push(node_val.get("applicationDefinition"));
        }
        hints.push(ProfilerHint {
            procedure: function_name,
            object: url,
            self_time_ms,
            total_time_ms: time.map_or(self_time_ms, |t| t.total_ms),
            hit_count,
            estimated,
            file: None,
            // Chrome frame rows are zero-based. Keep the candidate with its
            // frame through sorting, never expose it as a resolved location.
            line: workspace
                .and_then(|_| cf?.get("lineNumber")?.as_u64())
                .and_then(|row| u32::try_from(row).ok()?.checked_add(1)),
        });
    }

    // Resolve before sorting so each retained frame uses its own definition.
    if let Some(workspace) = workspace {
        resolve_source_locations(workspace, &mut hints, &definitions)?;
    }
    hints.sort_by(|a, b| {
        b.self_time_ms
            .partial_cmp(&a.self_time_ms)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    Ok(hints)
}

/// Map profiler hotspots to workspace source locations.
///
/// Iterates workspace files, parses procedure declarations, and resolves
/// the file + line for each hint whose `procedure` matches a declaration.
///
/// Matching is case-insensitive on the procedure name; the `object` field
/// (AL object name or codeunit name) is used to disambiguate when multiple
/// procedures share the same name.
pub fn profiler_hints(
    workspace: &Workspace,
    hotspots: &[serde_json::Value],
) -> Result<Vec<ProfilerHint>, ProfilerHintError> {
    let optional_f64 = |hotspot: &serde_json::Value,
                        index: usize,
                        field: &str|
     -> Result<f64, ProfilerHintError> {
        match hotspot.get(field) {
            None => Ok(0.0),
            Some(value) => value
                .as_f64()
                .filter(|value| value.is_finite())
                .ok_or_else(|| ProfilerHintError::InvalidHotspot {
                    reason: format!("hotspot {index} field '{field}' must be a finite number"),
                }),
        }
    };
    let optional_u64 = |hotspot: &serde_json::Value,
                        index: usize,
                        field: &str|
     -> Result<u64, ProfilerHintError> {
        match hotspot.get(field) {
            None => Ok(0),
            Some(value) => value
                .as_u64()
                .ok_or_else(|| ProfilerHintError::InvalidHotspot {
                    reason: format!("hotspot {index} field '{field}' must be an unsigned integer"),
                }),
        }
    };
    let mut hints = Vec::with_capacity(hotspots.len());
    for (index, hotspot) in hotspots.iter().enumerate() {
        let procedure = hotspot
            .get("procedure")
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| ProfilerHintError::InvalidHotspot {
                reason: format!("hotspot {index} requires a non-empty string field 'procedure'"),
            })?
            .to_string();
        let object = match hotspot.get("object") {
            None => String::new(),
            Some(value) => value
                .as_str()
                .ok_or_else(|| ProfilerHintError::InvalidHotspot {
                    reason: format!("hotspot {index} field 'object' must be a string"),
                })?
                .to_string(),
        };
        hints.push(ProfilerHint {
            procedure,
            object,
            self_time_ms: optional_f64(hotspot, index, "selfTimeMs")?,
            total_time_ms: optional_f64(hotspot, index, "totalTimeMs")?,
            hit_count: optional_u64(hotspot, index, "hitCount")?,
            estimated: false,
            file: None,
            line: None,
        });
    }

    resolve_source_locations(workspace, &mut hints, &[])?;
    Ok(hints)
}

/// Map profiler hints parsed from a profile file to workspace source locations.
///
/// This is the higher-level entry point used when a full `.alcpuprofile` is
/// available — combines `parse_profile` + `resolve_source_locations`.
pub fn profile_hints_with_locations(
    workspace: &Workspace,
    profile_json: &str,
) -> Result<Vec<ProfilerHint>, ProfilerHintError> {
    read_hints(profile_json, Some(workspace))
}

struct Location<'a> {
    file: &'a std::path::Path,
    object: &'a al_syntax::ObjectInfo,
    line: u32,
}

type Locations<'a> = HashMap<String, Vec<Location<'a>>>;

fn definition_identity(value: &serde_json::Value) -> Option<(&str, i64)> {
    Some((
        value.get("objectType")?.as_str()?,
        value.get("objectId")?.as_i64()?,
    ))
}

fn resolve_source_locations(
    workspace: &Workspace,
    hints: &mut [ProfilerHint],
    definitions: &[Option<&serde_json::Value>],
) -> Result<(), super::WorkspaceQueryError> {
    if hints.is_empty() {
        return Ok(());
    }
    let sources = crate::workspace_sources::snapshot(workspace)?;

    // A qualified key can still have overloads or namesakes. Keep all
    // declarations so neither workspace nor syntax traversal order wins.
    let mut locations = Locations::new();

    for source in &sources {
        // Per object declaration: in a multi-object file every procedure used
        // to be qualified with the first object's name, so a hint for the
        // second object's procedure never matched.
        let bytes = source.text.as_bytes();
        let mut declarations = Vec::new();
        al_syntax::walk_tree(source.tree.root_node(), &mut |node| {
            if matches!(node.kind(), "procedure_declaration" | "trigger_declaration") {
                declarations.push((node.start_byte(), node.range()));
            }
        });
        for (start_byte, range) in declarations {
            let Some(node) = source
                .tree
                .root_node()
                .descendant_for_byte_range(range.start_byte, range.end_byte)
            else {
                continue;
            };
            let object = &source.object_at_byte(start_byte).info;
            collect_proc_location(node, bytes, &source.path, object, &mut locations);
        }
    }

    for (index, hint) in hints.iter_mut().enumerate() {
        let frame_line = hint.line.take();
        let procedure = al_syntax::clean_identifier(&hint.procedure).identifier_key();
        let Some(candidates) = locations.get(&procedure) else {
            continue;
        };
        let object = hint.object.trim();
        let url = Url::parse(object).ok();
        let mut identity = None;
        if let Some(Some(definition)) = definitions.get(index) {
            let Some(pair) = definition_identity(definition) else {
                continue;
            };
            identity = Some(pair);
        }
        let mut file = None;
        let mut name = None;
        match url.as_ref().map(Url::scheme) {
            Some("file") => {
                let Some(path) = url.as_ref().and_then(|u| u.to_file_path().ok()) else {
                    continue;
                };
                file = Some(path);
            }
            Some("al-preview") => {
                // A decompiled preview row need not match the local source.
                // Its /Kind/Id/... path must agree with any node definition.
                let Some(mut parts) = url.as_ref().and_then(Url::path_segments) else {
                    continue;
                };
                let (Some(kind), Some(id)) = (
                    parts.next(),
                    parts.next().and_then(|s| s.parse::<i64>().ok()),
                ) else {
                    continue;
                };
                if identity.is_some_and(|(ty, n)| !ty.eq_ignore_ascii_case(kind) || n != id) {
                    continue;
                }
                identity = Some((kind, id));
            }
            _ if object.is_empty() || (url.is_some() && object.contains("://")) => {}
            _ => name = Some(al_syntax::clean_identifier(object)),
        }
        let matches = candidates.iter().filter(|loc| {
            file.as_ref().is_none_or(|path| path.as_path() == loc.file)
                && name
                    .as_ref()
                    .is_none_or(|n| loc.object.name.is_identifier(n))
                && identity.is_none_or(|(kind, id)| {
                    loc.object.kind.eq_ignore_ascii_case(kind) && loc.object.id == Some(id)
                })
        });
        let mut possible = matches.clone();
        let selected = match (possible.next(), possible.next()) {
            (Some(only), None) => only,
            (Some(_), Some(_)) if file.is_some() && frame_line.is_some() => {
                let mut exact = matches.filter(|loc| Some(loc.line) == frame_line);
                let (Some(only), None) = (exact.next(), exact.next()) else {
                    continue;
                };
                only
            }
            _ => continue,
        };
        hint.file = Some(selected.file.to_string_lossy().into_owned());
        hint.line = Some(selected.line);
    }
    Ok(())
}

fn declaration_line(node: tree_sitter::Node<'_>) -> u32 {
    al_syntax::procedure_keyword_row(node).unwrap_or_else(|| node.start_position().row) as u32 + 1
}

fn collect_proc_location<'a>(
    node: tree_sitter::Node<'_>,
    source: &[u8],
    file: &'a std::path::Path,
    object: &'a al_syntax::ObjectInfo,
    locations: &mut Locations<'a>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let Ok(name_text) = name_node.utf8_text(source) else {
        return;
    };
    let name = al_syntax::clean_identifier(name_text);
    if name.is_empty() {
        return;
    }
    locations
        .entry(name.identifier_key())
        .or_default()
        .push(Location {
            file,
            object,
            line: declaration_line(node),
        });
}

/// Build `CodeLensEntry` items for an open document from a set of active profiler hints.
///
/// For each procedure declaration in the document, this looks up whether an active
/// `ProfilerHint` matches (by file path + procedure name). When a match is found a lens
/// like `"⏱ 42ms · 3 samples"` is attached to the procedure's declaration line.
///
/// Returns an empty `Vec` when `active_hints` is empty, or when the `uri` cannot be
/// resolved to a file path.
pub fn profiler_code_lenses(
    active_hints: &[ProfilerHint],
    uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
) -> Vec<CodeLensEntry> {
    if active_hints.is_empty() {
        return vec![];
    }

    let file_path = match uri.to_file_path() {
        Ok(p) => p.to_string_lossy().to_string(),
        Err(_) => return vec![],
    };

    let mut by_proc = HashMap::new();
    for hint in active_hints {
        if let Some(ref hint_file) = hint.file {
            if hint_file == &file_path {
                by_proc
                    .entry((
                        al_syntax::clean_identifier(&hint.procedure).identifier_key(),
                        hint.line,
                    ))
                    .or_insert(hint);
            }
        }
    }

    if by_proc.is_empty() {
        return vec![];
    }

    let source = text.as_bytes();
    // Legacy callers may supply only a file. Discard those keys when a
    // second declaration in the document makes the target ambiguous.
    if by_proc.keys().any(|(_, line)| line.is_none()) {
        let mut seen = std::collections::HashSet::new();
        al_syntax::walk_tree(tree.root_node(), &mut |node| {
            if matches!(node.kind(), "procedure_declaration" | "trigger_declaration") {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(source).ok())
                {
                    let key = al_syntax::clean_identifier(name).identifier_key();
                    if !seen.insert(key.clone()) {
                        by_proc.remove(&(key, None));
                    }
                }
            }
        });
    }
    let lines = al_syntax::SourceLines::new(source);
    let mut lenses = Vec::new();
    collect_profiler_lenses(tree.root_node(), source, &lines, &by_proc, &mut lenses);
    lenses
}

fn collect_profiler_lenses(
    root: tree_sitter::Node,
    source: &[u8],
    lines: &al_syntax::SourceLines<'_>,
    by_proc: &HashMap<(String, Option<u32>), &ProfilerHint>,
    lenses: &mut Vec<CodeLensEntry>,
) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if matches!(node.kind(), "procedure_declaration" | "trigger_declaration") {
            if let Some(name_node) = node.child_by_field_name("name") {
                if let Ok(name_text) = name_node.utf8_text(source) {
                    let name_clean = name_text.unquote_identifier();
                    let name_lc = name_clean.identifier_key();
                    let line = declaration_line(node);
                    if let Some(hint) = by_proc
                        .get(&(name_lc.clone(), Some(line)))
                        .or_else(|| by_proc.get(&(name_lc, None)))
                    {
                        let start_row = name_node.start_position().row as u32;
                        let row_text = lines.line(name_node.start_position().row);
                        let start_col = al_syntax::byte_col_to_utf16_col(
                            row_text,
                            name_node.start_position().column,
                        );
                        let end_col = al_syntax::byte_col_to_utf16_col(
                            row_text,
                            name_node.end_position().column,
                        );
                        let range = Range {
                            start: crate::queries::Position {
                                line: start_row,
                                character: start_col,
                            },
                            end: crate::queries::Position {
                                line: start_row,
                                character: end_col,
                            },
                        };
                        let title = profiler_lens_title(hint);
                        lenses.push(CodeLensEntry {
                            range,
                            kind: crate::queries::code_lens::CodeLensKind::Profiler(title.clone()),
                            title,
                            test_target: None,
                        });
                    }
                }
            }
            // Do not recurse into procedure bodies — no nested procedures in AL.
            continue;
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }
}

/// Render a profiler lens title.
///
/// `hit_count` is a *sample* count, not a call count: in a Chrome-format CPU
/// profile it is the number of samples whose top frame was this node. Labelling
/// it "calls" told the reader a procedure called once that ran for 300 ms was
/// called 300 times.
fn profiler_lens_title(hint: &ProfilerHint) -> String {
    let ms = hint.self_time_ms.round() as u64;
    let samples = hint.hit_count;
    let sample_word = if samples == 1 { "sample" } else { "samples" };
    let about = if hint.estimated { "~" } else { "" };
    format!("⏱ {about}{ms}ms · {samples} {sample_word}")
}

/// Load profiler hints from a `.alcpuprofile` file on disk and activate them
/// on the workspace's profiler session.
///
/// Returns the number of hints mapped to source locations.
pub fn load_profile_file(
    workspace: &Workspace,
    profile_path: &str,
) -> Result<usize, ProfilerHintError> {
    let data = std::fs::read(profile_path).map_err(|source| ProfilerHintError::ReadProfile {
        path: profile_path.to_string(),
        source,
    })?;
    let json = String::from_utf8(data)?;

    let hints = profile_hints_with_locations(workspace, &json)?;
    let mapped = hints.iter().filter(|h| h.file.is_some()).count();

    let session = ProfilerSession::new(profile_path.to_string(), hints);
    match workspace.profiler_session.write() {
        Ok(mut guard) => *guard = Some(session),
        Err(poisoned) => {
            *poisoned.into_inner() = Some(session);
            workspace.profiler_session.clear_poison();
            tracing::warn!(
                "discarded poisoned profiler session during complete profile replacement"
            );
        }
    }

    Ok(mapped)
}

pub fn clear_profile(workspace: &Workspace) {
    match workspace.profiler_session.write() {
        Ok(mut guard) => *guard = None,
        Err(poisoned) => {
            *poisoned.into_inner() = None;
            workspace.profiler_session.clear_poison();
            tracing::warn!("discarded and repaired poisoned profiler session during clear");
        }
    }
}

/// Decode `row` (0-indexed) of `source` as UTF-8, or `""` on bad UTF-8 / OOB.
#[cfg(test)]
mod tests {
    use super::*;
    use al_syntax::AlParser;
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

    fn make_hotspot(
        procedure: &str,
        object: &str,
        self_ms: f64,
        total_ms: f64,
        hits: u64,
    ) -> serde_json::Value {
        serde_json::json!({
            "procedure": procedure,
            "object": object,
            "selfTimeMs": self_ms,
            "totalTimeMs": total_ms,
            "hitCount": hits
        })
    }

    const CODEUNIT_AL: &str = r#"codeunit 50100 "My Codeunit"
{
    procedure ProcessRecord()
    begin
        Message('hello');
    end;

    procedure ValidateEntry()
    begin
        Error('bad');
    end;
}"#;

    #[test]
    fn maps_hotspot_to_source_line() {
        let ws = workspace_with(vec![("/src/MyCodeunit.al", CODEUNIT_AL)]);

        let hotspots = vec![make_hotspot("ProcessRecord", "My Codeunit", 10.0, 10.0, 10)];

        let hints = profiler_hints(&ws, &hotspots).unwrap();
        assert_eq!(hints.len(), 1);

        let h = &hints[0];
        assert_eq!(h.procedure, "ProcessRecord");
        assert_eq!(h.self_time_ms, 10.0);
        assert!(h.file.is_some(), "Should resolve file path");
        assert!(h.line.is_some(), "Should resolve line number");
        assert_eq!(h.line.unwrap(), 3, "ProcessRecord is on line 3");
    }

    #[test]
    fn unmapped_hotspot_has_no_location() {
        let ws = workspace_with(vec![("/src/MyCodeunit.al", CODEUNIT_AL)]);

        let hotspots = vec![make_hotspot("NonExistentProc", "", 5.0, 5.0, 5)];

        let hints = profiler_hints(&ws, &hotspots).unwrap();
        assert_eq!(hints.len(), 1);
        assert!(hints[0].file.is_none(), "Unmapped proc should have no file");
        assert!(hints[0].line.is_none(), "Unmapped proc should have no line");
    }

    #[test]
    fn case_insensitive_procedure_matching() {
        let ws = workspace_with(vec![("/src/MyCodeunit.al", CODEUNIT_AL)]);

        // Profiler may emit different casing
        let hotspots = vec![make_hotspot("processrecord", "", 3.0, 3.0, 3)];

        let hints = profiler_hints(&ws, &hotspots).unwrap();
        assert_eq!(hints.len(), 1);
        assert!(
            hints[0].file.is_some(),
            "Case-insensitive match should find the file"
        );
    }

    #[test]
    fn empty_workspace_no_crash() {
        let ws = Workspace::new();
        let hotspots = vec![make_hotspot("SomeProc", "SomeObject", 1.0, 1.0, 1)];
        let hints = profiler_hints(&ws, &hotspots).unwrap();
        assert_eq!(hints.len(), 1);
        assert!(hints[0].file.is_none());
    }

    #[test]
    fn empty_hotspots_returns_empty() {
        let ws = workspace_with(vec![("/src/Test.al", CODEUNIT_AL)]);
        let hints = profiler_hints(&ws, &[]).unwrap();
        assert!(hints.is_empty());
    }

    #[test]
    fn parse_profile_from_json() {
        let profile_json = r#"{
            "nodes": [
                {
                    "id": 1,
                    "callFrame": {"functionName": "(root)", "url": ""},
                    "hitCount": 0
                },
                {
                    "id": 2,
                    "callFrame": {"functionName": "ProcessData", "url": "MyCU", "lineNumber": 5},
                    "hitCount": 25
                },
                {
                    "id": 3,
                    "callFrame": {"functionName": "(idle)", "url": ""},
                    "hitCount": 50
                }
            ],
            "startTime": 1000000,
            "endTime": 3000000
        }"#;

        let hints = parse_profile(profile_json).expect("should parse");
        assert_eq!(
            hints.len(),
            1,
            "Only non-internal nodes with hits: {:?}",
            hints
        );
        assert_eq!(hints[0].procedure, "ProcessData");
        assert_eq!(hints[0].hit_count, 25);
        assert_eq!(hints[0].self_time_ms, 25.0);
    }

    #[test]
    fn parse_profile_skips_internal_nodes() {
        let profile_json = r#"{
            "nodes": [
                {"id":1,"callFrame":{"functionName":"(root)","url":""},"hitCount":1},
                {"id":2,"callFrame":{"functionName":"(idle)","url":""},"hitCount":100},
                {"id":3,"callFrame":{"functionName":"(garbage collector)","url":""},"hitCount":5},
                {"id":4,"callFrame":{"functionName":"(program)","url":""},"hitCount":2},
                {"id":5,"callFrame":{"functionName":"RealProcedure","url":"MyCU"},"hitCount":10}
            ],
            "startTime":0,"endTime":1000000
        }"#;

        let hints = parse_profile(profile_json).expect("should parse");
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].procedure, "RealProcedure");
    }

    #[test]
    fn parse_profile_sorts_by_self_time_desc() {
        let profile_json = r#"{
            "nodes": [
                {"id":1,"callFrame":{"functionName":"LowHit","url":""},"hitCount":5},
                {"id":2,"callFrame":{"functionName":"HighHit","url":""},"hitCount":100},
                {"id":3,"callFrame":{"functionName":"MidHit","url":""},"hitCount":30}
            ],
            "startTime":0,"endTime":1000000
        }"#;

        let hints = parse_profile(profile_json).expect("should parse");
        assert_eq!(hints.len(), 3);
        assert_eq!(hints[0].procedure, "HighHit");
        assert_eq!(hints[1].procedure, "MidHit");
        assert_eq!(hints[2].procedure, "LowHit");
    }

    #[test]
    fn parse_profile_time_based_beats_hit_count() {
        // the node with FEWER hits but LARGER aggregated sampleExecutionTimes must
        // rank as the bigger hotspot — proving time-based beats count-based.
        //   ManyHits: hitCount 100, sampled once for 100µs  -> 0.1 ms
        //   FewHits:  hitCount  10, sampled once for 5000µs -> 5.0 ms
        let profile_json = r#"{
            "nodes": [
                {"id":2,"callFrame":{"functionName":"ManyHits","url":"a"},"hitCount":100},
                {"id":3,"callFrame":{"functionName":"FewHits","url":"b"},"hitCount":10}
            ],
            "samples":[2,3],
            "sampleExecutionTimes":[100,5000],
            "startTime":0,"endTime":1000000
        }"#;

        let hints = parse_profile(profile_json).expect("should parse");
        assert_eq!(hints.len(), 2);
        // Time-based ranking flips the count-based order.
        assert_eq!(hints[0].procedure, "FewHits");
        assert_eq!(hints[0].hit_count, 10);
        assert!(
            (hints[0].self_time_ms - 5.0).abs() < 1e-9,
            "FewHits self_time should be 5.0 ms, got {}",
            hints[0].self_time_ms
        );
        assert_eq!(hints[1].procedure, "ManyHits");
        assert_eq!(hints[1].hit_count, 100);
        assert!(
            (hints[1].self_time_ms - 0.1).abs() < 1e-9,
            "ManyHits self_time should be 0.1 ms, got {}",
            hints[1].self_time_ms
        );
    }

    #[test]
    fn parse_profile_mismatched_array_lengths_handled_gracefully() {
        // samples/sampleExecutionTimes of different lengths must not panic; only the
        // common prefix is aggregated. samples[0]=node 2 charged 1000µs=1.0 ms;
        // node 3 gets nothing.
        let profile_json = r#"{
            "nodes": [
                {"id":2,"callFrame":{"functionName":"Charged","url":"a"},"hitCount":2},
                {"id":3,"callFrame":{"functionName":"Uncharged","url":"b"},"hitCount":1}
            ],
            "samples":[2,2,3],
            "sampleExecutionTimes":[1000],
            "startTime":0,"endTime":1000000
        }"#;

        let hints = parse_profile(profile_json).expect("should parse");
        assert_eq!(hints.len(), 2, "both nodes reported, no panic: {hints:?}");
        assert_eq!(hints[0].procedure, "Charged");
        assert!(
            (hints[0].self_time_ms - 1.0).abs() < 1e-9,
            "Charged self_time should be 1.0 ms, got {}",
            hints[0].self_time_ms
        );
        assert_eq!(hints[1].procedure, "Uncharged");
        assert!(
            hints[1].self_time_ms.abs() < 1e-9,
            "Uncharged self_time should be 0.0 ms, got {}",
            hints[1].self_time_ms
        );
    }

    #[test]
    fn parse_profile_self_time_is_inclusive_minus_children() {
        // Built from CpuProfile / CpuProfileGenerator, not captured: replace with a
        // real CDX capture. timeDeltas are differences of inclusive times
        // (CpuProfileGenerator.cs:190-197) and must not be read as per node time.
        let profile_json = r#"{
            "nodes": [
                {"id":1,"callFrame":{"functionName":"(root)","url":""},"hitCount":0,"children":[2]},
                {"id":2,"callFrame":{"functionName":"A","url":"a"},"hitCount":2,"children":[3]},
                {"id":3,"callFrame":{"functionName":"B","url":"b"},"hitCount":3,"children":[]}
            ],
            "samples":[1,2,3],
            "timeDeltas":[10000,2000,5000],
            "sampleExecutionTimes":[10000,8000,3000],
            "startTime":0,"endTime":10000
        }"#;
        let hints = parse_profile(profile_json).expect("should parse");
        let a = hints.iter().find(|h| h.procedure == "A").unwrap();
        let b = hints.iter().find(|h| h.procedure == "B").unwrap();
        assert!((a.self_time_ms - 5.0).abs() < 1e-9, "{}", a.self_time_ms);
        assert!((a.total_time_ms - 8.0).abs() < 1e-9, "{}", a.total_time_ms);
        assert!((b.self_time_ms - 3.0).abs() < 1e-9);
        assert!((b.total_time_ms - 3.0).abs() < 1e-9);
        assert_eq!(hints[0].procedure, "A");
    }

    #[test]
    fn parse_profile_invalid_json_returns_error() {
        let result = parse_profile("not json");
        assert!(result.is_err());
    }

    #[test]
    fn parse_profile_missing_nodes_returns_error() {
        let result = parse_profile(r#"{"startTime":0,"endTime":1000}"#);
        assert!(result.is_err());
    }

    #[test]
    fn profile_hints_with_locations_resolves_source() {
        let ws = workspace_with(vec![("/src/MyCU.al", CODEUNIT_AL)]);

        let profile_json = r#"{
            "nodes": [
                {"id":1,"callFrame":{"functionName":"ProcessRecord","url":"My Codeunit"},"hitCount":50},
                {"id":2,"callFrame":{"functionName":"ValidateEntry","url":"My Codeunit"},"hitCount":20}
            ],
            "startTime":0,"endTime":1000000
        }"#;

        let hints = profile_hints_with_locations(&ws, profile_json).expect("should parse");
        assert_eq!(hints.len(), 2);

        let process = hints
            .iter()
            .find(|h| h.procedure == "ProcessRecord")
            .unwrap();
        let validate = hints
            .iter()
            .find(|h| h.procedure == "ValidateEntry")
            .unwrap();

        assert!(
            process.file.is_some(),
            "ProcessRecord should be mapped to file"
        );
        assert_eq!(process.line, Some(3), "ProcessRecord on line 3");
        assert!(
            validate.file.is_some(),
            "ValidateEntry should be mapped to file"
        );
        assert_eq!(validate.line, Some(8), "ValidateEntry on line 8");
    }

    #[test]
    fn disambiguates_same_proc_name_by_object_name() {
        let file_a = r#"codeunit 50100 "Alpha Codeunit"
{
    procedure OnAfterValidate()
    begin
        Message('alpha');
    end;
}"#;
        let file_b = r#"codeunit 50101 "Beta Codeunit"
{
    procedure OnAfterValidate()
    begin
        Message('beta');
    end;
}"#;
        let ws = workspace_with(vec![("/src/Alpha.al", file_a), ("/src/Beta.al", file_b)]);

        let hotspots_beta = vec![make_hotspot(
            "OnAfterValidate",
            "Beta Codeunit",
            20.0,
            20.0,
            20,
        )];
        let hints_beta = profiler_hints(&ws, &hotspots_beta).unwrap();
        assert_eq!(hints_beta.len(), 1);
        let h_beta = &hints_beta[0];
        assert!(
            h_beta.file.is_some(),
            "Should resolve file for Beta Codeunit"
        );
        assert!(
            h_beta.file.as_deref().unwrap_or("").contains("Beta"),
            "Should resolve to Beta.al, got: {:?}",
            h_beta.file
        );

        let hotspots_alpha = vec![make_hotspot(
            "OnAfterValidate",
            "Alpha Codeunit",
            10.0,
            10.0,
            10,
        )];
        let hints_alpha = profiler_hints(&ws, &hotspots_alpha).unwrap();
        assert_eq!(hints_alpha.len(), 1);
        let h_alpha = &hints_alpha[0];
        assert!(
            h_alpha.file.is_some(),
            "Should resolve file for Alpha Codeunit"
        );
        assert!(
            h_alpha.file.as_deref().unwrap_or("").contains("Alpha"),
            "Should resolve to Alpha.al, got: {:?}",
            h_alpha.file
        );

        let unqualified =
            profiler_hints(&ws, &[make_hotspot("OnAfterValidate", "", 5.0, 5.0, 5)]).unwrap();
        assert_eq!(unqualified[0].file, None);
        assert_eq!(unqualified[0].line, None);
    }

    #[test]
    fn file_uri_url_maps_to_that_file_even_when_another_object_has_the_same_procedure() {
        // `callFrame.url` is the file URI of the source (CpuProfileGenerator.cs:
        // 316-352). Built from the decompiled generator, not captured: replace
        // with a real CDX capture when one exists.
        let file_a = "codeunit 50100 \"Alpha\"\n{\n    procedure OnRun()\n    begin\n    end;\n}";
        let file_b = "codeunit 50101 \"Beta\"\n{\n\n    procedure OnRun()\n    begin\n    end;\n}";
        let ws = workspace_with(vec![("/src/Alpha.al", file_a), ("/src/Beta.al", file_b)]);
        let hints = profiler_hints(
            &ws,
            &[
                make_hotspot("OnRun", "file:///src/Beta.al", 9.0, 9.0, 9),
                make_hotspot("OnRun", "file:///src/Alpha.al", 8.0, 8.0, 8),
                make_hotspot("OnRun", "file:///src/Gamma.al", 7.0, 7.0, 7),
            ],
        )
        .unwrap();
        let beta = hints.iter().find(|h| h.self_time_ms == 9.0).unwrap();
        let alpha = hints.iter().find(|h| h.self_time_ms == 8.0).unwrap();
        let gamma = hints.iter().find(|h| h.self_time_ms == 7.0).unwrap();
        assert_eq!(beta.file.as_deref(), Some("/src/Beta.al"));
        assert_eq!(beta.line, Some(4));
        assert_eq!(alpha.file.as_deref(), Some("/src/Alpha.al"));
        assert_eq!(alpha.line, Some(3));
        // A file the workspace does not hold must not borrow another object's line.
        assert_eq!(gamma.file, None);
    }

    const GROUPED: &str = r#"codeunit 50110 "First Unit"
{
    procedure SharedName() begin end;
    procedure Choose(Value: Integer) begin end;
    procedure Choose(Value: Text) begin end;
}
codeunit 50111 "Second Unit"
{
    procedure SharedName() begin end;
    procedure "Say ""Hi"""() begin end;
}"#;
    const OTHER: &str = r#"codeunit 50112 "First Unit"
{
    procedure SharedName() begin end;
    procedure OnlyHere() begin end;
}"#;

    #[test]
    fn profiler_locations_require_unique_matches_within_the_given_scope() {
        let a = ("/src/Group.al", GROUPED);
        let b = ("/src/Other.al", OTHER);
        for files in [vec![a, b], vec![b, a]] {
            let ws = workspace_with(files);
            let cases = [
                ("Choose", "First Unit", None),
                ("SharedName", "First Unit", None),
                ("SharedName", "file:///src/Group.al", None),
                ("OnlyHere", "Second Unit", None),
                ("OnlyHere", "Missing", None),
                ("OnlyHere", "file:///src/Group.al", None),
                ("OnlyHere", "file:///src/Missing.al", None),
                ("OnlyHere", "", Some((b.0, 4))),
                ("OnlyHere", "al://runtime", Some((b.0, 4))),
                ("SharedName", "file:///src/Other.al", Some((b.0, 3))),
                ("sharedname", r#""SECOND UNIT""#, Some((a.0, 9))),
                (r#""Say ""Hi""""#, "Second Unit", Some((a.0, 10))),
            ];
            let hotspots: Vec<_> = cases
                .iter()
                .map(|(name, object, _)| make_hotspot(name, object, 1.0, 1.0, 1))
                .collect();
            let hints = profiler_hints(&ws, &hotspots).unwrap();
            assert_eq!(hints.len(), cases.len());
            for (hint, (name, object, expected)) in hints.iter().zip(cases) {
                assert_eq!(
                    (hint.file.as_deref(), hint.line),
                    (expected.map(|x| x.0), expected.map(|x| x.1)),
                    "{object}.{name}"
                );
            }
            let parsed = AlParser::parse_quick(GROUPED);
            let uri = Url::parse("file:///src/Group.al").unwrap();
            let lenses = profiler_code_lenses(&hints, &uri, GROUPED, &parsed.tree);
            let mut rows: Vec<_> = lenses.iter().map(|lens| lens.range.start.line).collect();
            rows.sort_unstable();
            assert_eq!(rows, [8, 9]);
        }
    }

    #[test]
    fn profiler_locations_use_exact_frame_rows_for_file_overloads() {
        let a = ("/src/Group.al", GROUPED);
        let b = ("/src/Other.al", OTHER);
        let profile = r#"{"nodes":[
            {"id":1,"hitCount":6,"callFrame":{"functionName":"Choose","url":"file:///src/Group.al","lineNumber":3}},
            {"id":2,"hitCount":5,"callFrame":{"functionName":"Choose","url":"file:///src/Group.al","lineNumber":4}},
            {"id":3,"hitCount":4,"callFrame":{"functionName":"Choose","url":"file:///src/Group.al"}},
            {"id":4,"hitCount":3,"callFrame":{"functionName":"Choose","url":"file:///src/Group.al","lineNumber":2}},
            {"id":5,"hitCount":2,"callFrame":{"functionName":"OnlyHere","url":"file:///src/Group.al","lineNumber":3}},
            {"id":6,"hitCount":1,"callFrame":{"functionName":"SharedName","url":"First Unit"}}
        ]}"#;
        assert!(parse_profile(profile)
            .unwrap()
            .iter()
            .all(|hint| hint.line.is_none()));
        let locations = [vec![a, b], vec![b, a]].map(|files| {
            let ws = workspace_with(files);
            profile_hints_with_locations(&ws, profile)
                .unwrap()
                .into_iter()
                .map(|h| (h.file, h.line))
                .collect::<Vec<_>>()
        });
        let expected = vec![
            (Some(a.0.to_string()), Some(4)),
            (Some(a.0.to_string()), Some(5)),
            (None, None),
            (None, None),
            (None, None),
            (None, None),
        ];
        assert_eq!(locations, [expected.clone(), expected]);
    }

    #[test]
    fn profiler_locations_keep_preview_identity_when_sorted() {
        let a = (
            "/src/A.al",
            "codeunit 7771 A { procedure IsEnabled() begin end; }",
        );
        let b = (
            "/src/B.al",
            "codeunit 7772 B { procedure IsEnabled() begin end; }",
        );
        let profile = r#"{"nodes":[
            {"id":1,"hitCount":1,"callFrame":{"functionName":"IsEnabled","url":"al-preview://allang/Codeunit/7771/Codeunit_7771.dal"},
             "applicationDefinition":{"objectType":"CodeUnit","objectId":7771}},
            {"id":2,"hitCount":4,"callFrame":{"functionName":"IsEnabled","url":"al-preview://allang/Codeunit/7772/Codeunit_7772.dal"},
             "applicationDefinition":{"objectType":"CodeUnit","objectId":7772}},
            {"id":3,"hitCount":3,"callFrame":{"functionName":"IsEnabled","url":""},
             "applicationDefinition":{"objectType":"Page","objectId":7771}},
            {"id":4,"hitCount":2,"callFrame":{"functionName":"IsEnabled","url":""},
             "applicationDefinition":{"objectType":"CodeUnit","objectId":7771}},
            {"id":5,"hitCount":5,"callFrame":{"functionName":"IsEnabled","url":"al-preview://allang/Codeunit/7772/Codeunit_7772.dal"},
             "applicationDefinition":{"objectType":"CodeUnit","objectId":7771}}
        ]}"#;
        for files in [vec![a], vec![a, b], vec![b, a]] {
            let second = (files.len() == 2).then_some(b.0);
            let hints = profile_hints_with_locations(&workspace_with(files), profile).unwrap();
            let paths: Vec<_> = hints.iter().map(|h| h.file.as_deref()).collect();
            assert_eq!(paths, [None, second, None, Some(a.0), Some(a.0)]);
        }
    }

    #[test]
    fn profiler_locations_reject_line_less_lenses_for_overloads() {
        let uri = Url::parse("file:///src/Group.al").unwrap();
        let parsed = AlParser::parse_quick(GROUPED);
        let hint = make_hint_with_file("Choose", "/src/Group.al", 5.0, 5);
        assert!(profiler_code_lenses(&[hint], &uri, GROUPED, &parsed.tree).is_empty());
    }

    #[test]
    fn profiler_session_clear() {
        let mut session = ProfilerSession::new(
            "/path/to/profile.alcpuprofile".to_string(),
            vec![ProfilerHint {
                procedure: "Test".to_string(),
                object: "TestCU".to_string(),
                self_time_ms: 10.0,
                total_time_ms: 10.0,
                hit_count: 10,
                estimated: false,
                file: None,
                line: None,
            }],
        );

        assert!(session.is_active());
        session.clear();
        assert!(!session.is_active());
        assert!(session.hints.is_empty());
    }

    fn make_hint_with_file(procedure: &str, file: &str, ms: f64, hits: u64) -> ProfilerHint {
        ProfilerHint {
            procedure: procedure.to_string(),
            object: String::new(),
            self_time_ms: ms,
            total_time_ms: ms,
            hit_count: hits,
            estimated: false,
            file: Some(file.to_string()),
            line: None,
        }
    }

    #[test]
    fn profiler_code_lenses_returns_lens_for_matching_procedure() {
        let uri = Url::parse("file:///src/MyCU.al").unwrap();
        let file_path = uri.to_file_path().unwrap().to_string_lossy().to_string();
        let hint = make_hint_with_file("ProcessRecord", &file_path, 42.0, 3);

        let parsed = AlParser::parse_quick(CODEUNIT_AL);
        let lenses = profiler_code_lenses(&[hint], &uri, CODEUNIT_AL, &parsed.tree);

        assert_eq!(lenses.len(), 1, "one lens expected for ProcessRecord");
        assert!(
            lenses[0].title.contains("42ms"),
            "lens should include timing: {}",
            lenses[0].title
        );
        assert!(
            lenses[0].title.contains("3 samples"),
            "lens should include the sample count: {}",
            lenses[0].title
        );
    }

    #[test]
    fn profiler_code_lenses_case_insensitive_match() {
        let uri = Url::parse("file:///src/MyCU.al").unwrap();
        let file_path = uri.to_file_path().unwrap().to_string_lossy().to_string();
        // Profiler may emit uppercase
        let hint = make_hint_with_file("PROCESSRECORD", &file_path, 10.0, 5);

        let parsed = AlParser::parse_quick(CODEUNIT_AL);
        let lenses = profiler_code_lenses(&[hint], &uri, CODEUNIT_AL, &parsed.tree);

        assert_eq!(
            lenses.len(),
            1,
            "case-insensitive match should produce a lens"
        );
    }

    #[test]
    fn profiler_code_lenses_empty_hints_returns_empty() {
        let uri = Url::parse("file:///src/MyCU.al").unwrap();
        let parsed = AlParser::parse_quick(CODEUNIT_AL);
        let lenses = profiler_code_lenses(&[], &uri, CODEUNIT_AL, &parsed.tree);
        assert!(
            lenses.is_empty(),
            "empty hints slice should produce no lenses"
        );
    }

    #[test]
    fn profiler_code_lenses_hint_for_different_file_is_ignored() {
        let uri = Url::parse("file:///src/MyCU.al").unwrap();
        let hint = make_hint_with_file("ProcessRecord", "/src/OtherCU.al", 99.0, 7);

        let parsed = AlParser::parse_quick(CODEUNIT_AL);
        let lenses = profiler_code_lenses(&[hint], &uri, CODEUNIT_AL, &parsed.tree);
        assert!(
            lenses.is_empty(),
            "hint from different file should produce no lenses"
        );
    }

    #[test]
    fn profiler_lens_title_names_samples_not_calls() {
        let hint = make_hint_with_file("P", "/f", 100.0, 5);
        assert_eq!(profiler_lens_title(&hint), "⏱ 100ms · 5 samples");
    }

    #[test]
    fn profiler_lens_title_singular() {
        let hint = make_hint_with_file("P", "/f", 1.0, 1);
        assert_eq!(profiler_lens_title(&hint), "⏱ 1ms · 1 sample");
    }

    #[test]
    fn profiler_lens_title_rounds_ms() {
        let hint = make_hint_with_file("P", "/f", 3.7, 2);
        assert_eq!(profiler_lens_title(&hint), "⏱ 4ms · 2 samples");
    }

    #[test]
    fn a_lens_marks_a_time_estimated_from_hits() {
        let profile = r#"{"nodes":[{"id":1,"callFrame":{"functionName":"P"},"hitCount":5}]}"#;
        let hints = parse_profile(profile).unwrap();
        assert_eq!(profiler_lens_title(&hints[0]), "⏱ ~5ms · 5 samples");
    }

    #[test]
    fn an_empty_profile_and_other_json_have_their_own_errors() {
        assert!(matches!(
            parse_profile(r#"{"kind":1}"#),
            Err(ProfilerHintError::EmptyProfile(_))
        ));
        assert!(matches!(
            parse_profile(r#"{"nodes":42}"#),
            Err(ProfilerHintError::NotAProfile(_))
        ));
    }

    #[test]
    fn load_profile_file_invalid_path_returns_error() {
        let ws = Workspace::new();
        let result = load_profile_file(&ws, "/nonexistent/path.alcpuprofile");
        assert!(
            result.is_err(),
            "nonexistent file should return Err, got Ok"
        );
    }

    #[test]
    fn clear_profile_removes_session() {
        let ws = Workspace::new();
        *ws.profiler_session
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(ProfilerSession::new(
            "/fake.alcpuprofile".to_string(),
            vec![make_hint_with_file("P", "/f", 1.0, 1)],
        ));

        assert!(ws
            .profiler_session
            .read()
            .unwrap()
            .as_ref()
            .unwrap()
            .is_active());

        clear_profile(&ws);

        assert!(
            ws.profiler_session.read().unwrap().is_none(),
            "session should be None after clear_profile"
        );
    }

    #[test]
    fn clear_profile_repairs_poisoned_session_state() {
        let ws = std::sync::Arc::new(Workspace::new());
        let poison_target = std::sync::Arc::clone(&ws);
        let _ = std::thread::spawn(move || {
            let _guard = poison_target.profiler_session.write().unwrap();
            panic!("poison profiler session for test");
        })
        .join();

        clear_profile(&ws);

        assert!(!ws.profiler_session.is_poisoned());
        assert!(ws.profiler_session.read().unwrap().is_none());
    }
}
