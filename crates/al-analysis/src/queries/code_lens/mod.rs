//! CodeLens query — reference count lenses on procedure/method/event declarations.

use al_syntax::IdentifierText;
use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use url::Url;

use super::Range;
use al_workspace::Workspace;

mod call_site;
#[cfg(test)]
mod indexed_tests;
pub(crate) mod references;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum CodeLensKind {
    Reference(usize),
    /// e.g. `"⏱ 42ms · 3 samples"`
    Profiler(String),
    Test(TestLensStatus),
    /// On an event publisher: how many workspace subscribers it has.
    Subscribers(usize),
    /// On an event subscriber: the event it handles, as shown in the title.
    EventSource(String),
}

impl CodeLensKind {
    /// The `workspace/executeCommand` command id a client invokes when this
    /// lens is clicked.
    ///
    /// Single source of truth shared with the LSP server's command dispatch
    /// (`al-lsp` `server::lsp::SUPPORTED_COMMANDS`) so a lens can never emit an
    /// id the server doesn't handle.
    #[must_use]
    pub fn command_id(&self) -> &'static str {
        match self {
            CodeLensKind::Reference(_) => "al.findReferences",
            CodeLensKind::Profiler(_) => "al.showProfiler",
            CodeLensKind::Test(_) => "al.runTest",
            CodeLensKind::Subscribers(_) => "al.showSubscribers",
            CodeLensKind::EventSource(_) => "al.showEventSource",
        }
    }
}

/// Every command id any `CodeLensKind` can emit. The LSP server asserts each is
/// backed by an `executeCommand` handler so no clickable lens is a no-op.
pub const LENS_COMMAND_IDS: &[&str] = &[
    "al.findReferences",
    "al.showProfiler",
    "al.runTest",
    "al.showSubscribers",
    "al.showEventSource",
];

/// Status of a single `[Test]` procedure as shown in a CodeLens.
///
/// Wire format is frozen — do not reorder or rename variants without
/// bumping the daemon protocol version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum TestLensStatus {
    NotRun,
    Running,
    Pass { duration_ms: Option<u64> },
    Fail { error: Option<String> },
    Skip,
}

pub struct CodeLensEntry {
    pub range: Range,
    pub title: String,
    /// Structured kind — the LSP server uses this to choose the command and (for Test lenses) the icon.
    pub kind: CodeLensKind,
    /// For Test lenses: which test the attached `al.runTest` command targets.
    /// Without this the command is unactionable — the client has no way to
    /// know which codeunit/method to run.
    pub test_target: Option<TestTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestTarget {
    pub codeunit_id: i32,
    pub method_name: String,
}

/// Return CodeLens entries for all referenceable symbols in the document.
///
/// Produces two kinds of lenses:
/// - **Reference lenses** — show how many times each procedure/trigger/event
///   is referenced across the workspace (e.g. `"3 references"`).
/// - **Profiler lenses** — shown only when a `.alcpuprofile` is loaded into the
///   workspace; display self-time and hit count for the procedure
///   (e.g. `"⏱ 42ms · 3 samples"`).
pub fn code_lens(workspace: &Workspace, uri: &Url) -> Result<Vec<CodeLensEntry>, String> {
    // The request runs without the generation lock. A concurrent edit must
    // never tag counts filtered by the old names with the new revision.
    let generation = workspace.generation_revision();
    let Some((text, tree)) = al_source::parsing::get_or_parse(&workspace.documents, uri) else {
        return Ok(vec![]);
    };

    let symbols = al_syntax::extract_document_symbols(&tree, &text);

    let procedures = symbols
        .iter()
        .flat_map(|sym| sym.children.iter().flatten().chain(std::iter::once(sym)))
        .filter(|sym| super::is_procedure_symbol(sym.kind.into()));
    let proc_names: Vec<_> = procedures.clone().map(|sym| sym.name.as_str()).collect();
    if proc_names.is_empty() {
        return profiler_lenses(workspace, uri, &text, &tree);
    }

    let test_lens_ctx = build_test_lens_context(workspace, uri, &text, &tree)?;
    let ref_counts = reference_counts(workspace, uri, &proc_names, generation)?;
    let mut seen = std::collections::HashSet::new();
    let repeated: std::collections::HashSet<_> = proc_names
        .iter()
        .map(|name| name.identifier_key())
        .filter(|name| !seen.insert(name.clone()))
        .collect();

    let mut lenses = Vec::new();
    for sym in procedures {
        let name_raw = sym.name.unquote_identifier();
        let count =
            reference_count_for_declaration(uri, sym.selection_range.start.into(), &ref_counts);
        if count != 0
            || !repeated.contains(&sym.name.identifier_key())
            || !overlaps(&tree, &text, sym)
        {
            lenses.push(CodeLensEntry {
                range: sym.selection_range.into(),
                title: reference_label(count),
                kind: CodeLensKind::Reference(count),
                test_target: None,
            });
        }
        if let Some((ctx, status)) = test_lens_ctx
            .as_ref()
            .and_then(|ctx| ctx.status_for(&name_raw).map(|status| (ctx, status)))
        {
            lenses.push(CodeLensEntry {
                range: sym.selection_range.into(),
                title: test_lens_title(&status),
                kind: CodeLensKind::Test(status),
                test_target: Some(TestTarget {
                    codeunit_id: ctx.codeunit_id,
                    method_name: name_raw.to_string(),
                }),
            });
        }
    }

    lenses.extend(event_lenses(workspace, &text, &tree, &symbols));
    lenses.extend(profiler_lenses(workspace, uri, &text, &tree)?);

    Ok(lenses)
}

/// The binder cannot count a call that could refer to either overload.
/// A zero on either declaration would be indistinguishable from unused code.
fn overlaps(tree: &tree_sitter::Tree, text: &str, sym: &al_syntax::SyntaxDocumentSymbol) -> bool {
    use crate::resolution::calls::{is_local, parameter_counts};
    let Some(node) = al_syntax::find_node_at_position(tree, text, sym.selection_range.start) else {
        return true;
    };
    let name = al_syntax::binding::outermost_name(node);
    let Some(arity) = name.parent().and_then(parameter_counts) else {
        return true;
    };
    let local = name.parent().is_some_and(is_local);
    super::definition::procedure_names_in_scope(tree, text.as_bytes(), &sym.name, node)
        .into_iter()
        .filter(|n| *n != name)
        .any(|other| {
            let Some(declaration) = other.parent() else {
                return true;
            };
            let Some(theirs) = parameter_counts(declaration) else {
                return true;
            };
            let shared = *theirs.start().max(arity.start())..=*theirs.end().min(arity.end());
            if shared.is_empty() {
                return false;
            }
            // Calls from other objects cannot reach a local overload and
            // bind to the visible one. Only calls inside the object stay open.
            !(local || is_local(declaration)) || own_calls_fit(text, name, &shared)
        })
}

/// Whether the object declaring `name` calls that name with an argument
/// count in `counts`, or with a count the parse cannot give.
fn own_calls_fit(text: &str, name: tree_sitter::Node<'_>, counts: &RangeInclusive<usize>) -> bool {
    use crate::resolution::calls::argument_count;
    let Some(object) = al_syntax::find_ancestor(name, |n| n.kind() == "object_declaration") else {
        return true;
    };
    let Ok(target) = name.utf8_text(text.as_bytes()) else {
        return true;
    };
    al_syntax::find_variable_references_under(object, text, target)
        .into_iter()
        .filter_map(|range| object.descendant_for_byte_range(range.start_byte, range.end_byte))
        .map(al_syntax::binding::outermost_name)
        .filter(|node| {
            !node.parent().is_some_and(|parent| {
                parent.child_by_field_name("name") == Some(*node)
                    && matches!(
                        parent.kind(),
                        "procedure_declaration" | "event_procedure_declaration"
                    )
            })
        })
        .any(|node| argument_count(node).is_none_or(|count| counts.contains(&count)))
}

/// A lens on each event publisher with its subscriber count, and on each
/// event subscriber naming the event it handles. Clicking one goes to the
/// other side of the event.
fn event_lenses(
    workspace: &Workspace,
    text: &str,
    tree: &tree_sitter::Tree,
    symbols: &[al_syntax::SyntaxDocumentSymbol],
) -> Vec<CodeLensEntry> {
    let procedures = symbols
        .iter()
        .flat_map(|symbol| std::iter::once(symbol).chain(symbol.children.iter().flatten()))
        .filter(|symbol| super::is_procedure_symbol(symbol.kind.into()));
    let mut lenses = Vec::new();
    let mut subscribers = None;
    for procedure in procedures {
        let range: Range = procedure.selection_range.into();
        match super::events::event_role(text, tree, range.start) {
            Some(super::events::EventRole::Publisher { object, event }) => {
                let subscribers = subscribers
                    .get_or_insert_with(|| super::events::workspace_subscribers(workspace));
                let count = subscribers
                    .get(&(object.identifier_key(), event.identifier_key()))
                    .map_or(0, Vec::len);
                let title = if count == 1 {
                    "1 subscriber".to_string()
                } else {
                    format!("{count} subscribers")
                };
                lenses.push(CodeLensEntry {
                    range,
                    title,
                    kind: CodeLensKind::Subscribers(count),
                    test_target: None,
                });
            }
            Some(super::events::EventRole::Subscriber {
                object_type,
                object,
                event,
            }) => {
                let label = format!("Handles {object_type} \"{object}\".{event}");
                lenses.push(CodeLensEntry {
                    range,
                    title: label.clone(),
                    kind: CodeLensKind::EventSource(label),
                    test_target: None,
                });
            }
            None => {}
        }
    }
    lenses
}

fn profiler_lenses(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
) -> Result<Vec<CodeLensEntry>, String> {
    let guard = workspace
        .profiler_session
        .read()
        .map_err(|_| "profiler session lock is poisoned".to_string())?;
    Ok(match guard.as_ref() {
        Some(session) if session.is_active() => {
            super::profiler_hints::profiler_code_lenses(&session.hints, uri, text, tree)
        }
        _ => vec![],
    })
}

struct TestLensContext {
    codeunit_id: i32,
    test_proc_names_lower: std::collections::HashSet<String>,
    store_snapshot: Option<Vec<al_types::TestRunRecord>>,
}

impl TestLensContext {
    fn status_for(&self, proc_name: &str) -> Option<TestLensStatus> {
        let lower = proc_name.identifier_key();
        if !self.test_proc_names_lower.contains(&lower) {
            return None;
        }
        let status = match &self.store_snapshot {
            None => TestLensStatus::NotRun,
            Some(records) => {
                let matching = records.iter().filter(|r| {
                    r.codeunit_id == self.codeunit_id && r.method_name.identifier_key() == lower
                });
                match matching.max_by_key(|r| r.timestamp) {
                    None => TestLensStatus::NotRun,
                    Some(r) => match r.status {
                        al_types::TestStatus::Pass => TestLensStatus::Pass {
                            duration_ms: r.duration_ms,
                        },
                        al_types::TestStatus::Fail => TestLensStatus::Fail {
                            error: r.error.clone(),
                        },
                        al_types::TestStatus::Skip => TestLensStatus::Skip,
                    },
                }
            }
        };
        Some(status)
    }
}

fn build_test_lens_context(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
) -> Result<Option<TestLensContext>, String> {
    let source = text.as_bytes();
    let root = tree.root_node();

    if !crate::queries::tests::has_test_subtype(root, source)
        && crate::queries::tests::collect_test_procedures(root, source).is_empty()
    {
        return Ok(None);
    }

    let Some(obj_info) = al_syntax::find_object_declaration(tree, text) else {
        return Ok(None);
    };
    if !al_syntax::language_data::is_test_container_kind(&obj_info.kind) {
        return Ok(None);
    }
    let Some(kind) = obj_info.kind.parse::<al_symbols::ObjectKind>().ok() else {
        return Ok(None);
    };
    let Some(codeunit_id) = kind.normalize_declaration_id(obj_info.id).ok() else {
        return Ok(None);
    };

    let test_procs = crate::queries::tests::collect_test_procedures(root, source);
    let test_proc_names_lower: std::collections::HashSet<String> =
        test_procs.iter().map(|p| p.name.identifier_key()).collect();

    if test_proc_names_lower.is_empty() {
        return Ok(None);
    }

    let store_snapshot = {
        let guard = workspace
            .test_results
            .read()
            .map_err(|_| "test-result store lock is poisoned".to_string())?;
        guard
            .as_ref()
            .map(|store| store.all_records())
            .transpose()
            .map_err(|error| format!("failed to read test-result history: {error}"))?
    };

    let _ = uri; // URI currently unused — codeunit_id identifies the codeunit.
    Ok(Some(TestLensContext {
        codeunit_id,
        test_proc_names_lower,
        store_snapshot,
    }))
}

/// Maximum number of bytes of a test failure message to embed in a code lens
/// title. Test runners can emit multi-KB stack traces; an unbounded title would
/// cause large LSP payloads and degrade UI rendering. Mirrors the JUnit
/// serializer's `MAX_FAILURE_MSG_BYTES`.
const MAX_ERROR_DISPLAY_BYTES: usize = 256;

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn test_lens_title(status: &TestLensStatus) -> String {
    match status {
        TestLensStatus::NotRun => "○ Not run".to_string(),
        TestLensStatus::Running => "⟳ Running…".to_string(),
        TestLensStatus::Pass {
            duration_ms: Some(duration_ms),
        } => format!("✓ Pass ({duration_ms}ms)"),
        TestLensStatus::Pass { duration_ms: None } => "✓ Pass".to_string(),
        TestLensStatus::Fail { error: Some(e) } => {
            if e.len() > MAX_ERROR_DISPLAY_BYTES {
                // Reserve 3 bytes for the "…" ellipsis (single 3-byte char).
                let head = truncate_utf8(e, MAX_ERROR_DISPLAY_BYTES - 3);
                format!("✗ Fail: {head}…")
            } else {
                format!("✗ Fail: {e}")
            }
        }
        TestLensStatus::Fail { error: None } => "✗ Fail".to_string(),
        TestLensStatus::Skip => "⊘ Skip".to_string(),
    }
}

fn reference_label(count: usize) -> String {
    if count == 1 {
        "1 reference".to_string()
    } else {
        format!("{} references", count)
    }
}

/// Document symbols supply the declaration name's UTF-16 position. This is
/// already the canonical key used by the binder. Asking it to rediscover
/// each declaration would search the same document once per procedure.
fn reference_count_for_declaration(
    uri: &Url,
    position: super::Position,
    counts: &HashMap<super::binding::BindKey, usize>,
) -> usize {
    counts
        .get(&(uri.to_string(), position.line, position.character))
        .copied()
        .unwrap_or(0)
}

/// [`references::build_reference_counts`], reused while the workspace generation and the
/// open document both still match.
fn reference_counts(
    workspace: &Workspace,
    current_uri: &Url,
    proc_names: &[&str],
    generation: u64,
) -> Result<Arc<HashMap<super::binding::BindKey, usize>>, String> {
    if al_project::cancel::cancelled() {
        return Err(references::CANCELLED.to_string());
    }
    let document = current_uri.to_string();
    if let Ok(cached) = workspace.code_lens_reference_counts.read() {
        if let Some(entry) = cached.as_ref() {
            if entry.generation == generation && entry.document == document {
                return Ok(Arc::clone(&entry.counts));
            }
        }
    }

    let counts = match references::reference_counts_per_file(workspace, current_uri, proc_names)? {
        Some(counts) => counts,
        None => references::build_reference_counts(workspace, current_uri)?,
    };
    if al_project::cancel::cancelled() {
        return Err(references::CANCELLED.to_string());
    }
    let counts = Arc::new(counts);
    if let Ok(mut slot) = workspace.code_lens_reference_counts.write() {
        if workspace.generation_revision() != generation {
            return Ok(counts);
        }
        *slot = Some(al_workspace::CodeLensReferenceCounts {
            generation,
            document,
            counts: Arc::clone(&counts),
        });
    }
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_workspace::Workspace;

    fn workspace_with_doc(uri: &Url, content: &str) -> Workspace {
        let ws = Workspace::new();
        ws.documents.open(uri.clone(), content.to_string()).unwrap();
        ws
    }

    #[test]
    fn command_id_maps_each_kind_to_a_listed_lens_command() {
        // Every kind's command id must be in LENS_COMMAND_IDS — this is the set
        // the LSP server asserts it handles, so a drift here is a dead lens.
        let kinds = [
            CodeLensKind::Reference(3),
            CodeLensKind::Profiler("⏱ 1ms · 1 sample".to_string()),
            CodeLensKind::Test(TestLensStatus::NotRun),
        ];
        for kind in &kinds {
            assert!(
                LENS_COMMAND_IDS.contains(&kind.command_id()),
                "command id {:?} for {:?} is not in LENS_COMMAND_IDS",
                kind.command_id(),
                kind
            );
        }
        // Exact wire ids — these are part of the client contract.
        assert_eq!(CodeLensKind::Reference(0).command_id(), "al.findReferences");
        assert_eq!(
            CodeLensKind::Profiler(String::new()).command_id(),
            "al.showProfiler"
        );
        assert_eq!(
            CodeLensKind::Test(TestLensStatus::NotRun).command_id(),
            "al.runTest"
        );
    }

    #[test]
    fn lens_command_ids_are_unique_and_complete() {
        let mut sorted = LENS_COMMAND_IDS.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            LENS_COMMAND_IDS.len(),
            "LENS_COMMAND_IDS contains duplicates"
        );
        let kinds = [
            CodeLensKind::Reference(0),
            CodeLensKind::Profiler(String::new()),
            CodeLensKind::Test(TestLensStatus::NotRun),
            CodeLensKind::Subscribers(0),
            CodeLensKind::EventSource(String::new()),
        ];
        for kind in &kinds {
            assert!(
                LENS_COMMAND_IDS.contains(&kind.command_id()),
                "{} is missing from LENS_COMMAND_IDS",
                kind.command_id()
            );
        }
        assert_eq!(
            LENS_COMMAND_IDS.len(),
            kinds.len(),
            "LENS_COMMAND_IDS lists a command no lens emits"
        );
    }

    #[test]
    fn test_code_lens_finds_procedures() {
        let uri = Url::parse("file:///test.al").unwrap();
        let src = r#"
codeunit 50100 MyCodeunit
{
    procedure DoSomething()
    begin
    end;

    procedure AlsoThis()
    begin
    end;
}
"#;
        let ws = workspace_with_doc(&uri, src);
        let lenses = code_lens(&ws, &uri).unwrap();

        assert!(
            lenses.len() >= 2,
            "expected at least 2 lenses, got {}",
            lenses.len()
        );

        let titles: Vec<&str> = lenses.iter().map(|l| l.title.as_str()).collect();
        for title in &titles {
            assert!(
                title.contains("reference"),
                "unexpected lens title: {}",
                title
            );
        }
    }

    #[test]
    fn test_code_lens_with_references() {
        let uri = Url::parse("file:///test.al").unwrap();
        let src = r#"
codeunit 50100 MyCodeunit
{
    procedure Greet()
    begin
        Greet();
        Greet();
    end;
}
"#;
        let ws = workspace_with_doc(&uri, src);
        let lenses = code_lens(&ws, &uri).unwrap();

        assert!(
            !lenses.is_empty(),
            "expected at least one lens for Greet procedure"
        );

        let greet_lens = lenses.iter().find(|l| l.title.contains("reference"));
        assert!(greet_lens.is_some(), "no reference lens found for Greet");

        assert_ne!(
            greet_lens.unwrap().title,
            "0 references",
            "reference count must not be zero"
        );
    }

    #[test]
    fn reference_lens_uses_declaration_binding_not_method_text() {
        let uri_a = Url::parse("file:///project/A.al").unwrap();
        let src_a = r#"codeunit 50100 "A"
{
    procedure Post()
    begin
        Post();
    end;
}"#;
        let src_b = r#"codeunit 50101 "B"
{
    procedure Post()
    begin
        Post();
    end;
}"#;
        let ws = workspace_with_doc(&uri_a, src_a);
        // B is deliberately indexed but unopened: cross-workspace CodeLens
        // must retain binding awareness for background files too.
        ws.file_index
            .add_file(std::path::PathBuf::from("/project/B.al"), src_b.to_string());

        let lenses = code_lens(&ws, &uri_a).unwrap();
        let post = lenses
            .iter()
            .find(|lens| matches!(lens.kind, CodeLensKind::Reference(_)))
            .expect("Post reference lens");
        assert_eq!(post.title, "1 reference");
        assert_eq!(post.kind, CodeLensKind::Reference(1));
    }

    #[test]
    fn reference_lens_counts_event_subscriber_attribute() {
        let publisher_uri = Url::parse("file:///project/Publisher.al").unwrap();
        let publisher = r#"codeunit 50100 "Publisher"
{
    [IntegrationEvent(false, false)]
    procedure OnAfterPost()
    begin
    end;
}"#;
        let subscriber = r#"codeunit 50101 "Subscriber"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Publisher", 'OnAfterPost', '', false, false)]
    local procedure HandleAfterPost()
    begin
    end;
}"#;
        let ws = workspace_with_doc(&publisher_uri, publisher);
        ws.file_index.add_file(
            std::path::PathBuf::from("/project/Subscriber.al"),
            subscriber.to_string(),
        );

        let lenses = code_lens(&ws, &publisher_uri).unwrap();
        let event = lenses
            .iter()
            .find(|lens| matches!(lens.kind, CodeLensKind::Reference(_)))
            .expect("event reference lens");
        assert_eq!(event.title, "1 reference");
        assert_eq!(event.kind, CodeLensKind::Reference(1));
    }

    /// `record_member_bindings` used to read only the file's *first* object
    /// declaration, so a subscriber to an event published by the second object
    /// in a file bound to nothing and the event's lens read "0 references".
    /// An event publisher shows how many subscribers it has, and a subscriber
    /// names the event it handles. Each opens the other side of the event,
    /// which a global editor task used to do for whatever the cursor was on.
    #[test]
    fn event_lenses_link_a_publisher_and_its_subscribers() {
        let publisher_uri = Url::parse("file:///project/Publishers.al").unwrap();
        let publishers = r#"codeunit 50101 "Second CU"
{
    [IntegrationEvent(false, false)]
    procedure OnAfterShip()
    begin
    end;
}"#;
        let subscriber_uri = Url::parse("file:///project/Subscriber.al").unwrap();
        let subscriber = r#"codeunit 50102 "Subscriber"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Second CU", 'OnAfterShip', '', false, false)]
    local procedure HandleAfterShip()
    begin
    end;
}"#;
        let ws = workspace_with_doc(&publisher_uri, publishers);
        ws.documents
            .open(subscriber_uri.clone(), subscriber.to_string())
            .unwrap();
        ws.file_index.add_file(
            std::path::PathBuf::from("/project/Subscriber.al"),
            subscriber.to_string(),
        );

        let lenses = code_lens(&ws, &publisher_uri).unwrap();
        let publisher_lens = lenses
            .iter()
            .find(|lens| matches!(lens.kind, CodeLensKind::Subscribers(_)))
            .expect("the publisher has a subscriber lens");
        assert_eq!(publisher_lens.title, "1 subscriber");
        assert_eq!(publisher_lens.kind.command_id(), "al.showSubscribers");

        let lenses = code_lens(&ws, &subscriber_uri).unwrap();
        let subscriber_lens = lenses
            .iter()
            .find(|lens| matches!(lens.kind, CodeLensKind::EventSource(_)))
            .expect("the subscriber has an event lens");
        assert_eq!(
            subscriber_lens.title,
            "Handles Codeunit \"Second CU\".OnAfterShip"
        );
        assert_eq!(subscriber_lens.kind.command_id(), "al.showEventSource");
    }

    #[test]
    fn reference_lens_counts_a_subscriber_to_a_second_object_in_the_file() {
        let publisher_uri = Url::parse("file:///project/Publishers.al").unwrap();
        let publishers = r#"codeunit 50100 "First CU"
{
    procedure Unrelated()
    begin
    end;
}

codeunit 50101 "Second CU"
{
    [IntegrationEvent(false, false)]
    procedure OnAfterShip()
    begin
    end;
}"#;
        let subscriber = r#"codeunit 50102 "Subscriber"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Second CU", 'OnAfterShip', '', false, false)]
    local procedure HandleAfterShip()
    begin
    end;
}"#;
        let ws = workspace_with_doc(&publisher_uri, publishers);
        ws.file_index.add_file(
            std::path::PathBuf::from("/project/Subscriber.al"),
            subscriber.to_string(),
        );

        let lenses = code_lens(&ws, &publisher_uri).unwrap();
        let titles: Vec<&str> = lenses
            .iter()
            .filter(|lens| matches!(lens.kind, CodeLensKind::Reference(_)))
            .map(|lens| lens.title.as_str())
            .collect();
        assert!(
            lenses
                .iter()
                .any(|lens| lens.kind == CodeLensKind::Reference(1)),
            "the subscriber to the second object's event must be counted, got {titles:?}"
        );
    }

    /// AL permits a parameterless call with no parentheses, which the
    /// grammar spells with no `call_suffix`. Those call sites were never
    /// recorded, so the lens read "0 references".
    #[test]
    fn reference_lens_counts_a_parenthesis_less_call() {
        let uri = Url::parse("file:///project/Bare.al").unwrap();
        let ws = workspace_with_doc(
            &uri,
            "codeunit 50100 \"Bare\"\n\
             {\n\
             \x20   procedure Refresh()\n\
             \x20   begin\n\
             \x20   end;\n\
             \n\
             \x20   procedure Caller()\n\
             \x20   var\n\
             \x20       V: Integer;\n\
             \x20   begin\n\
             \x20       Refresh;\n\
             \x20       V := 5;\n\
             \x20   end;\n\
             }\n",
        );

        let lenses = code_lens(&ws, &uri).unwrap();
        let refresh = lenses
            .iter()
            .find(|lens| {
                matches!(lens.kind, CodeLensKind::Reference(_)) && lens.range.start.line == 2
            })
            .expect("Refresh reference lens");
        assert_eq!(
            refresh.kind,
            CodeLensKind::Reference(1),
            "{}",
            refresh.title
        );
    }

    #[test]
    fn reference_lens_counts_a_keyword_name_and_calls_in_brackets() {
        let uri = Url::parse("file:///project/Code.al").unwrap();
        let ws = workspace_with_doc(
            &uri,
            "codeunit 50100 Post\n{\n    local procedure Code(): Integer\n    begin\n    end;\n\n    trigger OnRun()\n    var\n        Kept: array[9] of Integer;\n    begin\n        Code();\n        Kept[1] := Kept[Code()];\n        if 1 in [2, Code()] then;\n    end;\n}\n",
        );
        let lenses = code_lens(&ws, &uri).unwrap();
        assert!(
            lenses
                .iter()
                .any(|lens| lens.range.start.line == 2 && lens.kind == CodeLensKind::Reference(3)),
            "{:?}",
            lenses.iter().map(|lens| &lens.title).collect::<Vec<_>>()
        );
    }

    /// An assignment target sits in the same syntactic shape as a bare call,
    /// so it must not be counted.
    #[test]
    fn reference_lens_does_not_count_an_assignment_target() {
        let uri = Url::parse("file:///project/Assign.al").unwrap();
        let ws = workspace_with_doc(
            &uri,
            "codeunit 50100 \"Assign\"\n\
             {\n\
             \x20   procedure Value()\n\
             \x20   begin\n\
             \x20   end;\n\
             \n\
             \x20   procedure Caller()\n\
             \x20   var\n\
             \x20       Value: Integer;\n\
             \x20   begin\n\
             \x20       Value := 5;\n\
             \x20   end;\n\
             }\n",
        );

        let lenses = code_lens(&ws, &uri).unwrap();
        let value = lenses
            .iter()
            .find(|lens| {
                matches!(lens.kind, CodeLensKind::Reference(_)) && lens.range.start.line == 2
            })
            .expect("Value reference lens");
        assert_eq!(value.kind, CodeLensKind::Reference(0), "{}", value.title);
    }

    /// Building the counts walks every workspace file, so a fresh build per
    /// request made the lens cost proportional to the project.
    #[test]
    fn reference_counts_are_reused_until_the_generation_changes() {
        let uri = Url::parse("file:///project/Cached.al").unwrap();
        let ws = workspace_with_doc(
            &uri,
            "codeunit 50100 \"Cached\"\n{\n    procedure Post()\n    begin\n    end;\n}",
        );

        let counts = || reference_counts(&ws, &uri, &["Post"], ws.generation_revision()).unwrap();
        let first = counts();
        let second = counts();
        assert!(
            Arc::ptr_eq(&first, &second),
            "an unchanged workspace must reuse the counts"
        );

        ws.mark_generation_changed();
        let third = counts();
        assert!(
            !Arc::ptr_eq(&second, &third),
            "a changed workspace must rebuild the counts"
        );
    }

    #[test]
    fn test_code_lens_empty_file() {
        let uri = Url::parse("file:///empty.al").unwrap();
        let ws = workspace_with_doc(&uri, "");
        let lenses = code_lens(&ws, &uri).unwrap();
        assert!(lenses.is_empty(), "empty file should produce no lenses");
    }

    #[test]
    fn test_code_lens_unknown_uri() {
        let uri = Url::parse("file:///does_not_exist.al").unwrap();
        let ws = Workspace::new();
        let lenses = code_lens(&ws, &uri).unwrap();
        assert!(lenses.is_empty(), "unknown URI should produce no lenses");
    }

    #[test]
    fn test_reference_label_values() {
        assert_eq!(reference_label(0), "0 references");
        assert_eq!(reference_label(1), "1 reference");
        assert_eq!(reference_label(2), "2 references");
        assert_eq!(reference_label(100), "100 references");
    }

    use crate::queries::profiler_hints::{ProfilerHint, ProfilerSession};

    fn workspace_with_doc_and_profile(
        uri: &Url,
        content: &str,
        hints: Vec<ProfilerHint>,
    ) -> Workspace {
        let ws = workspace_with_doc(uri, content);
        let file_path = uri.to_file_path().unwrap().to_string_lossy().to_string();
        let hints_with_file: Vec<ProfilerHint> = hints
            .into_iter()
            .map(|mut h| {
                h.file = Some(file_path.clone());
                h
            })
            .collect();
        *ws.profiler_session
            .write()
            .unwrap_or_else(|e| e.into_inner()) =
            Some(ProfilerSession::new(file_path, hints_with_file));
        ws
    }

    const PROF_SRC: &str = r#"codeunit 50100 MyCodeunit
{
    procedure SlowProc()
    begin
    end;

    procedure FastProc()
    begin
    end;
}
"#;

    #[test]
    fn test_profiler_lenses_added_when_session_active() {
        let uri = Url::parse("file:///test.al").unwrap();
        let hint = ProfilerHint {
            procedure: "SlowProc".to_string(),
            object: "MyCodeunit".to_string(),
            self_time_ms: 42.0,
            total_time_ms: 42.0,
            hit_count: 3,
            estimated: false,
            file: None,
            line: None,
        };
        let ws = workspace_with_doc_and_profile(&uri, PROF_SRC, vec![hint]);
        let lenses = code_lens(&ws, &uri).unwrap();

        let prof_lenses: Vec<&CodeLensEntry> =
            lenses.iter().filter(|l| l.title.contains('⏱')).collect();
        assert_eq!(
            prof_lenses.len(),
            1,
            "expected 1 profiler lens, got {}: {:?}",
            prof_lenses.len(),
            lenses.iter().map(|l| &l.title).collect::<Vec<_>>()
        );
        assert_eq!(prof_lenses[0].title, "⏱ 42ms · 3 samples");
    }

    #[test]
    fn test_profiler_lens_single_call_label() {
        let uri = Url::parse("file:///test.al").unwrap();
        let hint = ProfilerHint {
            procedure: "SlowProc".to_string(),
            object: "MyCodeunit".to_string(),
            self_time_ms: 7.0,
            total_time_ms: 7.0,
            hit_count: 1,
            estimated: false,
            file: None,
            line: None,
        };
        let ws = workspace_with_doc_and_profile(&uri, PROF_SRC, vec![hint]);
        let lenses = code_lens(&ws, &uri).unwrap();
        let prof_lenses: Vec<&CodeLensEntry> =
            lenses.iter().filter(|l| l.title.contains('⏱')).collect();
        assert_eq!(prof_lenses.len(), 1);
        assert_eq!(prof_lenses[0].title, "⏱ 7ms · 1 sample");
    }

    #[test]
    fn test_no_profiler_lenses_without_session() {
        let uri = Url::parse("file:///test.al").unwrap();
        let ws = workspace_with_doc(&uri, PROF_SRC);
        let lenses = code_lens(&ws, &uri).unwrap();
        let prof_lenses: Vec<&CodeLensEntry> =
            lenses.iter().filter(|l| l.title.contains('⏱')).collect();
        assert!(
            prof_lenses.is_empty(),
            "no profiler session should produce no profiler lenses"
        );
    }

    #[test]
    fn test_profiler_lens_unmatched_procedure() {
        let uri = Url::parse("file:///test.al").unwrap();
        let file_path = uri.to_file_path().unwrap().to_string_lossy().to_string();
        let hint = ProfilerHint {
            procedure: "NonExistentProc".to_string(),
            object: "MyCodeunit".to_string(),
            self_time_ms: 5.0,
            total_time_ms: 5.0,
            hit_count: 2,
            estimated: false,
            file: Some(file_path.clone()),
            line: None,
        };
        let ws = workspace_with_doc(&uri, PROF_SRC);
        *ws.profiler_session
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(ProfilerSession::new(file_path, vec![hint]));
        let lenses = code_lens(&ws, &uri).unwrap();
        let prof_lenses: Vec<&CodeLensEntry> =
            lenses.iter().filter(|l| l.title.contains('⏱')).collect();
        assert!(
            prof_lenses.is_empty(),
            "unmatched procedure should produce no profiler lens"
        );
    }

    use al_types::{TestRunRecord, TestStatus};

    const TEST_CODEUNIT_SRC: &str = r#"codeunit 50200 "My Tests"
{
    Subtype = Test;

    [Test]
    procedure TestAlpha()
    begin
    end;

    [Test]
    procedure TestBeta()
    begin
    end;

    procedure HelperProc()
    begin
    end;
}
"#;

    fn workspace_with_test_results(
        uri: &Url,
        content: &str,
        records: Vec<TestRunRecord>,
    ) -> Workspace {
        use std::io::Write;
        let ws = workspace_with_doc(uri, content);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("test-results.json");
        let mut f = std::fs::File::create(&path).expect("create");
        for r in &records {
            let line = serde_json::to_string(r).expect("serialize");
            writeln!(f, "{line}").expect("write");
        }
        f.flush().expect("flush");
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let store = rt
            .block_on(al_workspace::TestResultStore::open(path))
            .expect("open");
        *ws.test_results.write().unwrap_or_else(|e| e.into_inner()) =
            Some(std::sync::Arc::new(store));
        // Keep the tempdir alive for the lifetime of the test by leaking
        // it; the OS reclaims on process exit.
        std::mem::forget(dir);
        ws
    }

    fn test_lenses(lenses: &[CodeLensEntry]) -> Vec<&CodeLensEntry> {
        lenses
            .iter()
            .filter(|l| matches!(l.kind, CodeLensKind::Test(_)))
            .collect()
    }

    #[test]
    fn test_lens_not_run_when_no_history() {
        let uri = Url::parse("file:///my_tests.al").unwrap();
        let ws = workspace_with_doc(&uri, TEST_CODEUNIT_SRC);
        let lenses = code_lens(&ws, &uri).unwrap();
        let tl = test_lenses(&lenses);
        assert_eq!(tl.len(), 2, "expected 2 test lenses (one per [Test] proc)");
        for l in &tl {
            assert_eq!(
                l.kind,
                CodeLensKind::Test(TestLensStatus::NotRun),
                "expected NotRun when no history"
            );
            assert!(l.title.contains("Not run"), "title should say 'Not run'");
        }
    }

    #[test]
    fn test_lens_pass_when_history_shows_pass() {
        let uri = Url::parse("file:///my_tests.al").unwrap();
        let record = TestRunRecord {
            codeunit_id: 50200,
            method_name: "TestAlpha".to_string(),
            status: TestStatus::Pass,
            duration_ms: Some(123),
            error: None,
            timestamp: 1000,
            codeunit_name: "MyCodeunit".into(),
        };
        let ws = workspace_with_test_results(&uri, TEST_CODEUNIT_SRC, vec![record]);
        let lenses = code_lens(&ws, &uri).unwrap();
        let tl = test_lenses(&lenses);
        let alpha_lens = tl
            .iter()
            .find(|l| l.title.contains("Pass"))
            .expect("expected a Pass lens for TestAlpha");
        assert_eq!(
            alpha_lens.kind,
            CodeLensKind::Test(TestLensStatus::Pass {
                duration_ms: Some(123)
            })
        );
    }

    #[test]
    fn test_lens_pass_without_duration_does_not_invent_zero_ms() {
        let uri = Url::parse("file:///my_tests.al").unwrap();
        let record = TestRunRecord {
            codeunit_id: 50200,
            method_name: "TestAlpha".to_string(),
            status: TestStatus::Pass,
            duration_ms: None,
            error: None,
            timestamp: 1000,
            codeunit_name: "MyCodeunit".into(),
        };
        let ws = workspace_with_test_results(&uri, TEST_CODEUNIT_SRC, vec![record]);
        let lenses = code_lens(&ws, &uri).unwrap();
        let alpha_lens = test_lenses(&lenses)
            .into_iter()
            .find(|lens| matches!(lens.kind, CodeLensKind::Test(TestLensStatus::Pass { .. })))
            .expect("expected a Pass lens for TestAlpha");
        assert_eq!(alpha_lens.title, "✓ Pass");
        assert_eq!(
            alpha_lens.kind,
            CodeLensKind::Test(TestLensStatus::Pass { duration_ms: None })
        );
    }

    #[test]
    fn test_lens_fail_with_error_message() {
        let uri = Url::parse("file:///my_tests.al").unwrap();
        let record = TestRunRecord {
            codeunit_id: 50200,
            method_name: "TestBeta".to_string(),
            status: TestStatus::Fail,
            duration_ms: None,
            error: Some("Assert failed: expected true".to_string()),
            timestamp: 2000,
            codeunit_name: "MyCodeunit".into(),
        };
        let ws = workspace_with_test_results(&uri, TEST_CODEUNIT_SRC, vec![record]);
        let lenses = code_lens(&ws, &uri).unwrap();
        let tl = test_lenses(&lenses);
        let beta_lens = tl
            .iter()
            .find(|l| l.title.contains("Fail"))
            .expect("expected a Fail lens for TestBeta");
        assert_eq!(
            beta_lens.kind,
            CodeLensKind::Test(TestLensStatus::Fail {
                error: Some("Assert failed: expected true".to_string())
            })
        );
        assert!(
            beta_lens.title.contains("Assert failed"),
            "Fail title should include error: {}",
            beta_lens.title
        );
    }

    // Regression: an oversized failure message must be truncated in the title
    // so we never embed multi-KB stack traces in the LSP payload.
    #[test]
    fn test_lens_title_truncates_long_error() {
        let long_error = "x".repeat(10_000);
        let status = TestLensStatus::Fail {
            error: Some(long_error.clone()),
        };
        let title = test_lens_title(&status);
        // The prefix "✗ Fail: " plus at most MAX_ERROR_DISPLAY_BYTES bytes of
        // error plus a 3-byte ellipsis. Far smaller than the 10 KB input.
        assert!(
            title.len() < "✗ Fail: ".len() + MAX_ERROR_DISPLAY_BYTES + 4,
            "title not truncated: {} bytes",
            title.len()
        );
        assert!(title.starts_with("✗ Fail: "));
        assert!(title.ends_with('…'), "expected ellipsis suffix: {title}");
    }

    #[test]
    fn test_lens_title_keeps_short_error() {
        let status = TestLensStatus::Fail {
            error: Some("boom".to_string()),
        };
        assert_eq!(test_lens_title(&status), "✗ Fail: boom");
    }

    #[test]
    fn test_lens_history_mismatch_returns_not_run() {
        let uri = Url::parse("file:///my_tests.al").unwrap();
        // Record is for "TestGamma" which does not exist in this file.
        let record = TestRunRecord {
            codeunit_id: 50200,
            method_name: "TestGamma".to_string(),
            status: TestStatus::Pass,
            duration_ms: Some(50),
            error: None,
            timestamp: 1000,
            codeunit_name: "MyCodeunit".into(),
        };
        let ws = workspace_with_test_results(&uri, TEST_CODEUNIT_SRC, vec![record]);
        let lenses = code_lens(&ws, &uri).unwrap();
        let tl = test_lenses(&lenses);
        assert_eq!(tl.len(), 2);
        for l in &tl {
            assert_eq!(
                l.kind,
                CodeLensKind::Test(TestLensStatus::NotRun),
                "unmatched history should result in NotRun"
            );
        }
    }

    #[test]
    fn test_lens_non_test_proc_gets_no_test_lens() {
        let uri = Url::parse("file:///my_tests.al").unwrap();
        let ws = workspace_with_doc(&uri, TEST_CODEUNIT_SRC);
        let lenses = code_lens(&ws, &uri).unwrap();
        let helper_test_lenses: Vec<&CodeLensEntry> = lenses
            .iter()
            .filter(|l| matches!(l.kind, CodeLensKind::Test(_)) && l.title.contains("Helper"))
            .collect();
        assert!(
            helper_test_lenses.is_empty(),
            "HelperProc should not have a test lens"
        );
    }

    #[test]
    fn code_lens_reports_poisoned_profiler_state() {
        let uri = Url::parse("file:///profile_poison.al").unwrap();
        let ws = std::sync::Arc::new(workspace_with_doc(&uri, "codeunit 50100 Empty { }"));
        let poison_target = std::sync::Arc::clone(&ws);
        let _ = std::thread::spawn(move || {
            let _guard = poison_target.profiler_session.write().unwrap();
            panic!("poison profiler session for test");
        })
        .join();

        let error = match code_lens(&ws, &uri) {
            Err(error) => error,
            Ok(_) => panic!("poisoned profiler state must not produce code lenses"),
        };
        assert!(
            error.contains("profiler session lock is poisoned"),
            "{error}"
        );
    }

    #[test]
    fn code_lens_reports_poisoned_test_result_state() {
        let uri = Url::parse("file:///test_results_poison.al").unwrap();
        let ws = std::sync::Arc::new(workspace_with_doc(&uri, TEST_CODEUNIT_SRC));
        let poison_target = std::sync::Arc::clone(&ws);
        let _ = std::thread::spawn(move || {
            let _guard = poison_target.test_results.write().unwrap();
            panic!("poison test-result store for test");
        })
        .join();

        let error = match code_lens(&ws, &uri) {
            Err(error) => error,
            Ok(_) => panic!("poisoned test-result state must not produce code lenses"),
        };
        assert!(
            error.contains("test-result store lock is poisoned"),
            "{error}"
        );
    }

    /// A partial line left by a killed process must not take the run/debug
    /// lenses away from every test in the file.
    #[test]
    fn code_lens_survives_a_corrupt_test_result_line() {
        let uri = Url::parse("file:///test_results_corrupt.al").unwrap();
        let ws = workspace_with_doc(&uri, TEST_CODEUNIT_SRC);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("test-results.json");
        std::fs::write(&path, "not json\n").expect("write corrupt history");
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let store = runtime
            .block_on(al_workspace::TestResultStore::open(path.clone()))
            .expect("open");
        let store = std::sync::Arc::new(store);
        *ws.test_results
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(std::sync::Arc::clone(&store));

        let lenses = code_lens(&ws, &uri).expect("one unreadable line must not fail code lenses");
        assert!(!lenses.is_empty());

        let error = runtime
            .block_on(store.verify())
            .expect_err("the damage is still reportable");
        assert!(error.to_string().contains("line 1"), "{error}");
    }
}
