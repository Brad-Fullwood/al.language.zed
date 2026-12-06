//! The passes that run after a typing pause: what they compute after edits
//! typed one character at a time, and how many files they read.
//!
//! Each typed character runs what `did_change` runs: the document and the
//! file index take the new text (`on_document_change`), then the fast
//! per-file pass of the edited file. A pause runs the transaction refresh of
//! the edited file and then the project pass, as the server's debounced
//! tasks do.

use std::path::PathBuf;

use al_project::config::AlConfig;
use al_workspace::Workspace;
use url::Url;

use super::diagnostics::{
    syntax_diagnostics_fast_at_root, transaction_diagnostics_for_uri,
    workspace_syntax_diagnostics_at_root,
};
use super::pass_rows::{pass_work, PassWork};
use super::transaction_lint::tests::{
    graph_and_findings, install_dependency_source_package, open_and_index, reuse_caller,
    reuse_helper, reuse_page, reuse_table, DEPENDENCY_WRITER,
};

fn uri_of(name: &str) -> Url {
    Url::parse(&format!("file:///proj/{name}.al")).unwrap()
}

/// What `did_change` runs for one typed state of `name`.
fn type_state(ws: &Workspace, name: &str, text: &str) {
    let uri = uri_of(name);
    open_and_index(ws, &uri, text);
    drop(syntax_diagnostics_fast_at_root(
        ws,
        &uri,
        &AlConfig::default(),
        None,
    ));
}

/// What the server runs after a pause in typing into `name`: the transaction
/// refresh of that file, then the project pass.
fn pause(ws: &Workspace, name: &str) {
    drop(transaction_diagnostics_for_uri(
        ws,
        &uri_of(name),
        &AlConfig::default(),
        None,
    ));
    drop(workspace_syntax_diagnostics_at_root(ws, &AlConfig::default(), None).unwrap());
    drop(super::code_lens::code_lens(ws, &uri_of(name)).unwrap());
}

/// The project pass result of `ws`, one row per file, with each diagnostic
/// written out in full.
fn project_diagnostics(ws: &Workspace) -> Vec<(PathBuf, Vec<String>)> {
    let mut rows: Vec<(PathBuf, Vec<String>)> =
        workspace_syntax_diagnostics_at_root(ws, &AlConfig::default(), None)
            .unwrap()
            .into_iter()
            .map(|(path, diagnostics)| {
                (
                    path,
                    diagnostics
                        .iter()
                        .map(|found| format!("{found:?}"))
                        .collect(),
                )
            })
            .collect();
    rows.sort();
    rows
}

/// The states an editor sends while `before` becomes `after`: the
/// characters between the common start and end deleted one at a time from
/// the right, then the new ones typed one at a time.
fn typed_states(before: &str, after: &str) -> Vec<String> {
    assert!(before.is_ascii() && after.is_ascii());
    let prefix = before
        .bytes()
        .zip(after.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = before[prefix..]
        .bytes()
        .rev()
        .zip(after[prefix..].bytes().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (head, tail) = (&before[..prefix], &before[before.len() - suffix..]);
    let removed = &before[prefix..before.len() - suffix];
    let added = &after[prefix..after.len() - suffix];
    let mut states: Vec<String> = (0..removed.len())
        .rev()
        .map(|kept| format!("{head}{}{tail}", &removed[..kept]))
        .collect();
    states.extend((1..=added.len()).map(|typed| format!("{head}{}{tail}", &added[..typed])));
    states
}

fn parses(text: &str) -> bool {
    !al_syntax::AlParser::parse_quick(text)
        .tree
        .root_node()
        .has_error()
}

/// Two writers that reach the same commit, so the message of that finding
/// names the path the graph walk meets first.
const ROUTE_A: &str = r#"codeunit 50110 "Route A"
{
    procedure Go()
    var
        Customer: Record Customer;
        Sink: Codeunit "Sink";
        Legacy: Codeunit "Legacy";
    begin
        Customer.Modify();
        Legacy.Old();
        Sink.Done();
    end;
}"#;

const ROUTE_B: &str = r#"codeunit 50111 "Route B"
{
    procedure Go()
    var
        Customer: Record Customer;
        Sink: Codeunit "Sink";
    begin
        Customer.Insert();
        Sink.Done();
    end;
}"#;

const SINK: &str = r#"codeunit 50112 "Sink"
{
    procedure Done()
    begin
        Commit();
    end;
}"#;

/// One procedure name declared twice in one object: the walks resolve the
/// node once.
const OVERLOADS: &str = r#"codeunit 50113 "Overloads"
{
    procedure Write(Value: Integer)
    var
        Customer: Record Customer;
    begin
        Customer.Modify();
    end;

    procedure Write(Value: Text)
    begin
        Commit();
    end;

    procedure Both()
    begin
        Write(1);
        Write('a');
    end;
}"#;

/// A workspace event and its subscriber: the publisher reaches the
/// subscriber through the subscription edge of the graph.
const EVENTS: &str = r#"codeunit 50114 "Events"
{
    procedure Raise()
    var
        Customer: Record Customer;
    begin
        Customer.Modify();
        OnDone();
    end;

    [IntegrationEvent(false, false)]
    procedure OnDone()
    begin
    end;
}"#;

const SUBSCRIBER: &str = r#"codeunit 50115 "Subscriber"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Events", 'OnDone', '', false, false)]
    local procedure HandleDone()
    begin
        Commit();
    end;
}"#;

const LEGACY: &str = r#"codeunit 50116 "Legacy"
{
    [Obsolete('Use New.', '25.0')]
    procedure Old()
    begin
    end;

    procedure New()
    begin
    end;
}"#;

fn base_files() -> Vec<(&'static str, String)> {
    vec![
        ("Caller", reuse_caller("        Helper.Run();")),
        ("Helper", reuse_helper("procedure Run()")),
        ("Table", reuse_table("                Helper.Run();")),
        ("Page", reuse_page("                    Helper.Run();")),
        ("RouteA", ROUTE_A.to_string()),
        ("RouteB", ROUTE_B.to_string()),
        ("Sink", SINK.to_string()),
        ("Overloads", OVERLOADS.to_string()),
        ("Events", EVENTS.to_string()),
        ("Subscriber", SUBSCRIBER.to_string()),
        ("Legacy", LEGACY.to_string()),
    ]
}

/// A workspace with the dependency package and `files` opened.
fn workspace_of(files: &[(&str, String)]) -> (Workspace, tempfile::TempDir) {
    let ws = Workspace::new();
    let package =
        install_dependency_source_package(&ws, &[("src/DependencyWriter.al", DEPENDENCY_WRITER)]);
    for (name, text) in files {
        open_and_index(&ws, &uri_of(name), text);
    }
    (ws, package)
}

fn with_file(
    files: &[(&'static str, String)],
    name: &str,
    text: &str,
) -> Vec<(&'static str, String)> {
    files
        .iter()
        .map(|(file, old)| {
            (
                *file,
                if *file == name {
                    text.to_string()
                } else {
                    old.clone()
                },
            )
        })
        .collect()
}

type Results = (
    (Vec<String>, Vec<String>, Vec<String>),
    Vec<(PathBuf, Vec<String>)>,
    Vec<(String, Vec<String>)>,
);

fn results(ws: &Workspace) -> Results {
    (graph_and_findings(ws), project_diagnostics(ws), lenses(ws))
}

/// The code lenses of every open document: each lens's line, column and
/// title.
fn lenses(ws: &Workspace) -> Vec<(String, Vec<String>)> {
    let mut uris = ws.documents.open_uris();
    uris.sort();
    uris.into_iter()
        .map(|uri| {
            let lenses = super::code_lens::code_lens(ws, &uri)
                .unwrap()
                .into_iter()
                .map(|lens| {
                    format!(
                        "{}:{} {}",
                        lens.range.start.line, lens.range.start.character, lens.title
                    )
                })
                .collect();
            (uri.to_string(), lenses)
        })
        .collect()
}

fn fresh_results(files: &[(&str, String)]) -> Results {
    let (fresh, _package) = workspace_of(files);
    results(&fresh)
}

/// The typed sequences: the file, its text before typing, its text after.
fn typed_sequences() -> Vec<(&'static str, &'static str, String, String)> {
    let caller = |body: &str| reuse_caller(body);
    let caller_with_counter = reuse_caller("        Helper.Run();")
        .replace("    var\n", "    var\n        Counter: Integer;\n");
    vec![
        (
            "a statement in a body",
            "Caller",
            caller("        Helper.Run();"),
            caller("        Helper.Run();\n        Customer.Modify(); Commit();"),
        ),
        (
            "a statement that calls a procedure of another object",
            "Caller",
            caller("        Customer.Modify();"),
            caller("        Customer.Modify();\n        Helper.Other();"),
        ),
        (
            "a new local variable declaration",
            "Caller",
            caller("        Helper.Run();"),
            caller_with_counter,
        ),
        (
            "a new var section typed into a procedure that has none",
            "Helper",
            reuse_helper("procedure Run()"),
            reuse_helper("procedure Run()\n    var\n        Counter: Integer;"),
        ),
        (
            "a new procedure typed from nothing",
            "Helper",
            reuse_helper("procedure Run()"),
            reuse_helper(
                "procedure Added()\n    begin\n        Commit();\n    end;\n\n    procedure Run()",
            ),
        ),
        (
            "a procedure renamed character by character",
            "Helper",
            reuse_helper("procedure Run()"),
            reuse_helper("procedure Start()"),
        ),
        (
            "a line deleted character by character",
            "Caller",
            caller("        Helper.Run();\n        Customer.Modify();"),
            caller("        Helper.Run();"),
        ),
        (
            "a commit typed into a sink that two routes reach",
            "Sink",
            SINK.to_string(),
            SINK.replace("        Commit();", "        Commit();\n        Commit();"),
        ),
        (
            "an overload body",
            "Overloads",
            OVERLOADS.to_string(),
            OVERLOADS.replace("        Commit();", "        Customer.Modify();\n        Commit();")
                .replace(
                    "    procedure Write(Value: Text)\n    begin",
                    "    procedure Write(Value: Text)\n    var\n        Customer: Record Customer;\n    begin",
                ),
        ),
    ]
}

/// After each typed sequence the graphs, the transaction findings and the
/// project diagnostics equal those of a fresh workspace with the same text.
/// A second run pauses at the first state that does not parse: there the
/// project diagnostics equal those of a fresh workspace with the broken text.
#[test]
fn typed_sequences_match_a_fresh_workspace() {
    for (case, name, before, after) in typed_sequences() {
        let start = with_file(&base_files(), name, &before);
        let end = with_file(&base_files(), name, &after);
        let expected = fresh_results(&end);
        let states = typed_states(&before, &after);
        assert_eq!(states.last(), Some(&after), "{case}");

        // Typed straight through, one pause at the end.
        let (ws, _package) = workspace_of(&start);
        pause(&ws, name);
        for state in &states {
            type_state(&ws, name, state);
        }
        pause(&ws, name);
        assert_eq!(results(&ws), expected, "{case}: typed straight through");

        // A pause at the first state that does not parse, then to the end.
        let Some(broken) = states.iter().find(|state| !parses(state)) else {
            continue;
        };
        let (ws, _package) = workspace_of(&start);
        pause(&ws, name);
        let mut typed = states.iter();
        for state in typed.by_ref() {
            type_state(&ws, name, state);
            if state == broken {
                break;
            }
        }
        pause(&ws, name);
        let broken_files = with_file(&base_files(), name, broken);
        assert_eq!(
            results(&ws),
            fresh_results(&broken_files),
            "{case}: at the state that does not parse"
        );
        for state in typed {
            type_state(&ws, name, state);
        }
        pause(&ws, name);
        assert_eq!(
            results(&ws),
            expected,
            "{case}: after a pause on a broken state"
        );
    }
}

/// Each edit kind of `every_kind_of_edit_matches_a_fresh_build`, whole and
/// typed, gives the project diagnostics of a fresh workspace too.
#[test]
fn every_kind_of_edit_gives_the_project_diagnostics_of_a_fresh_workspace() {
    let caller_with_helper_type = |helper_type: &str| {
        reuse_caller("        Helper.Run();").replace(
            "Helper: Codeunit \"Helper\";",
            &format!("Helper: Codeunit {helper_type};"),
        )
    };
    let cases: Vec<(&str, Vec<(&str, String)>)> = vec![
        (
            "two files edited before one build",
            vec![
                (
                    "Caller",
                    reuse_caller("        Helper.Run();\n        Writer.WriteCustomer();"),
                ),
                ("Table", reuse_table("                Commit();")),
            ],
        ),
        (
            "a variable type change",
            vec![("Caller", caller_with_helper_type("\"Dependency Writer\""))],
        ),
        (
            "a table trigger body",
            vec![(
                "Table",
                reuse_table("                Rec.Modify();\n                Helper.Other();"),
            )],
        ),
        (
            "a page field trigger body",
            vec![(
                "Page",
                reuse_page("                    Rec.Modify();\n                    Commit();"),
            )],
        ),
        (
            "a preprocessor branch edited in a body",
            vec![(
                "Caller",
                reuse_caller(
                    "#if not CLEAN\n        Helper.Other();\n#else\n        Helper.Run();\n#endif",
                ),
            )],
        ),
        (
            "an attribute change",
            vec![("Helper", reuse_helper("[TryFunction]\n    procedure Run()"))],
        ),
        (
            "a procedure added",
            vec![(
                "Helper",
                reuse_helper(
                    "procedure Added()\n    begin\n        Commit();\n    end;\n\n    procedure Run()",
                ),
            )],
        ),
        (
            "a procedure removed",
            vec![(
                "Helper",
                "codeunit 50101 \"Helper\"\n{\n    procedure Run()\n    begin\n    end;\n}"
                    .to_string(),
            )],
        ),
        (
            "a signature change",
            vec![("Helper", reuse_helper("procedure Run(Value: Integer)"))],
        ),
    ];
    for (case, edits) in cases {
        let mut end = base_files();
        for (name, text) in &edits {
            end = with_file(&end, name, text);
        }
        let expected = fresh_results(&end);

        let (ws, _package) = workspace_of(&base_files());
        pause(&ws, edits[0].0);
        for (name, text) in &edits {
            type_state(&ws, name, text);
        }
        pause(&ws, edits[0].0);
        assert_eq!(results(&ws), expected, "{case}: whole edits");

        let (ws, _package) = workspace_of(&base_files());
        pause(&ws, edits[0].0);
        let mut files = base_files();
        for (name, text) in &edits {
            let before = files.iter().find(|file| file.0 == *name).unwrap().1.clone();
            for state in typed_states(&before, text) {
                type_state(&ws, name, &state);
            }
            files = with_file(&files, name, text);
        }
        pause(&ws, edits[0].0);
        assert_eq!(results(&ws), expected, "{case}: typed");
    }
}

/// The edited file of the cost workspace, before typing.
const EDITED: &str = r#"codeunit 50190 "Edited"
{
    procedure Run()
    var
        Buffer: Record "Filler Table";
        First: Codeunit "Filler 0";
    begin
        Buffer.Modify();
        First.Work0();
    end;

    procedure Second()
    begin
        Run();
    end;

    procedure Third()
    begin
    end;
}"#;

const FILLERS: usize = 197;

/// A workspace of 200 files: `Edited` (open), a table, an object with an
/// obsolete procedure, and 197 codeunits that write and call each other. The
/// startup passes have run.
fn cost_workspace() -> Workspace {
    let ws = Workspace::new();
    let add = |name: &str, text: String| {
        ws.file_index
            .add_file(PathBuf::from(format!("/proj/{name}.al")), text);
    };
    add(
        "FillerTable",
        "table 50189 \"Filler Table\"\n{\n    fields\n    {\n        field(1; \"Code\"; Code[20]) { }\n    }\n}"
            .to_string(),
    );
    add("Legacy", LEGACY.to_string());
    for i in 0..FILLERS {
        let next = (i + 1) % FILLERS;
        let legacy = if i % 10 == 0 {
            "        Legacy.Old();\n"
        } else {
            ""
        };
        add(
            &format!("Filler{i}"),
            format!(
                r#"codeunit {id} "Filler {i}"
{{
    procedure Work{i}()
    var
        Buffer: Record "Filler Table";
        Next: Codeunit "Filler {next}";
        Legacy: Codeunit "Legacy";
    begin
        Buffer.Modify();
{legacy}        Next.Work{next}();
    end;
}}"#,
                id = 50200 + i,
            ),
        );
    }
    type_state(&ws, "Edited", EDITED);
    pause(&ws, "Edited");
    assert_eq!(ws.file_index.files.len(), FILLERS + 3);
    ws
}

/// The work of typing `before` into `after` in `Edited`, and of the pause
/// after it.
fn typing_cost(after: &str) -> (PassWork, PassWork) {
    let ws = cost_workspace();
    let start = pass_work(&ws);
    for state in typed_states(EDITED, after) {
        type_state(&ws, "Edited", &state);
    }
    let typed = pass_work(&ws);
    pause(&ws, "Edited");
    (typed - start, pass_work(&ws) - typed)
}

/// Each part of the pause read at most two files.
fn assert_reads_at_most_two(case: &str, paused: PassWork) {
    assert!(paused.call_sites <= 2, "{case}: call sites of {paused:?}");
    assert!(paused.effects <= 2, "{case}: effects of {paused:?}");
    assert!(paused.syntax <= 2, "{case}: syntax of {paused:?}");
    assert!(paused.bound <= 2, "{case}: bound files of {paused:?}");
    assert!(paused.obsolete <= 2, "{case}: obsolete scans of {paused:?}");
    assert!(paused.arch <= 2, "{case}: architecture files of {paused:?}");
    assert!(
        paused.lens_declarations <= 2,
        "{case}: code lens declarations of {paused:?}"
    );
    assert!(
        paused.lens_sites <= 2,
        "{case}: code lens sites of {paused:?}"
    );
}

/// A 60 character statement typed into a body, then a pause, reads the
/// edited file and no other.
#[test]
fn a_statement_typed_into_a_body_reads_only_the_edited_file() {
    let after = EDITED.replace(
        "        First.Work0();\n",
        "        First.Work0();\n        Message('typing probe abcdefghijklmnopqrstuvwxyz 01234567');\n",
    );
    let (typing, paused) = typing_cost(&after);
    eprintln!("statement: while typing {typing:?}, after the pause {paused:?}");
    assert_reads_at_most_two("statement", paused);
}

/// A local variable declaration typed into a `var` section, at its start and
/// at its end, then a pause, reads the edited file and no other. Some of the
/// states typed do not parse.
#[test]
fn a_local_variable_typed_into_a_var_section_reads_only_the_edited_file() {
    for (case, after) in [
        (
            "at the start",
            EDITED.replace("    var\n", "    var\n        Tmp: Integer;\n"),
        ),
        (
            "at the end",
            EDITED.replacen("    begin\n", "        Tmp: Integer;\n    begin\n", 1),
        ),
        // While `var` and the declaration are typed, the parse loses the
        // procedure after this one.
        (
            "in a new var section",
            EDITED.replace(
                "    procedure Second()\n    begin",
                "    procedure Second()\n    var\n        Tmp: Integer;\n    begin",
            ),
        ),
    ] {
        assert!(typed_states(EDITED, &after)
            .iter()
            .any(|state| !parses(state)));
        let (typing, paused) = typing_cost(&after);
        eprintln!("local variable {case}: while typing {typing:?}, after the pause {paused:?}");
        assert_reads_at_most_two(case, paused);
    }
}

/// After an edit that changes the declarations of a file, the next build
/// reuses the kept one when the declarations are back to the kept ones, and
/// is a full build when they differ or when a package load came after the
/// edit.
#[test]
fn a_declaration_edit_reuses_the_kept_build_only_when_the_declarations_match() {
    let (ws, _package) = workspace_of(&base_files());
    pause(&ws, "Helper");
    let reused = || ws.call_graph_reuse_counts().0;

    let start = reused();
    type_state(&ws, "Helper", &reuse_helper("procedure Runx()"));
    type_state(&ws, "Helper", &reuse_helper("procedure Run()"));
    pause(&ws, "Helper");
    assert_eq!(reused(), start + 1, "declarations back to the kept ones");
    assert_eq!(results(&ws), fresh_results(&base_files()));

    let start = reused();
    type_state(&ws, "Helper", &reuse_helper("procedure Runx()"));
    pause(&ws, "Helper");
    assert_eq!(reused(), start, "declarations changed");
    let renamed = with_file(&base_files(), "Helper", &reuse_helper("procedure Runx()"));
    assert_eq!(results(&ws), fresh_results(&renamed));

    let start = reused();
    type_state(&ws, "Helper", &reuse_helper("procedure Run()"));
    let _second =
        install_dependency_source_package(&ws, &[("src/DependencyWriter.al", DEPENDENCY_WRITER)]);
    pause(&ws, "Helper");
    assert_eq!(reused(), start, "a package load after the edit");
    assert_eq!(results(&ws), fresh_results(&base_files()));
}

/// The kept syntax findings follow the lint rules of each request: a rule
/// turned off drops its findings, and turned on again brings them back.
#[test]
fn the_kept_syntax_findings_follow_the_lint_rules_of_each_request() {
    let (ws, _package) = workspace_of(&base_files());
    let lint_codes = |config: &AlConfig| -> Vec<String> {
        let mut codes: Vec<String> = workspace_syntax_diagnostics_at_root(&ws, config, None)
            .unwrap()
            .into_iter()
            .flat_map(|(_, found)| found)
            .filter(|found| found.source == "al-lint")
            .map(|found| found.code)
            .collect();
        codes.sort();
        codes
    };
    let all = lint_codes(&AlConfig::default());
    let off = all
        .first()
        .expect("the base files have a lint finding")
        .clone();
    let mut config = AlConfig::default();
    config.native_lint_rules.insert(off.clone(), false);
    let fewer = lint_codes(&config);
    assert!(!fewer.contains(&off), "{off} still reported");
    assert_eq!(
        fewer,
        all.iter()
            .filter(|code| **code != off)
            .cloned()
            .collect::<Vec<_>>()
    );
    assert_eq!(lint_codes(&AlConfig::default()), all);
}

/// A transaction pass and a project syntax walk that run after their request
/// was cancelled read no file and keep nothing, so the next request gets the
/// result of a workspace that never saw the cancelled one.
#[test]
fn a_cancelled_pause_reads_no_file_and_keeps_nothing() {
    let ws = cost_workspace();
    // A new procedure gives a new insight graph, so the effects of every
    // file and the syntax findings of the edited one are not kept.
    let added = EDITED.replace(
        "    procedure Third()",
        "    procedure Fourth()\n    begin\n    end;\n\n    procedure Third()",
    );
    type_state(&ws, "Edited", &added);
    // The shared call graph build runs to the end for a cancelled request
    // too, as other requests read it, so it is built first.
    drop(ws.get_or_build_call_graph().unwrap());
    let flag = al_project::cancel::CancelFlag::default();
    flag.cancel();
    let config = AlConfig::default();
    let before = pass_work(&ws);
    let (transaction, syntax) = al_project::cancel::run_with(&flag, || {
        (
            transaction_diagnostics_for_uri(&ws, &uri_of("Edited"), &config, None),
            workspace_syntax_diagnostics_at_root(&ws, &config, None),
        )
    });
    let read = pass_work(&ws) - before;
    eprintln!("files read after the cancel: {read:?}");
    assert_eq!(read, PassWork::default(), "files read after the cancel");
    assert!(transaction.is_empty(), "{transaction:?}");
    assert!(
        matches!(syntax, Err(super::WorkspaceQueryError::Cancelled)),
        "{syntax:?}"
    );
    let fresh = cost_workspace();
    type_state(&fresh, "Edited", &added);
    assert_eq!(results(&ws), results(&fresh));
}
