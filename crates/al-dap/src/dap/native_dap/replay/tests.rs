//! Tests for the replay: the engine on synthetic contexts, the DAP session on
//! a synthetic archive, and parity with Microsoft's adapter on real
//! snapshots (ignored, it needs `AL_SNAPSHOT_PARITY_ZIP` and
//! `AL_SNAPSHOT_PARITY_ORACLE_DIR`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;

use al_bc::snapshot::archive::{
    ExceptionContext, FormatVersion, LineContext, MethodContext, ObjectId, ObjectType,
    SnapshotArchive, SourcePosition, SourceSpan, StackFrame, Variable,
};
use serde_json::{json, Value};

use super::engine::{Engine, Pos, Step};
use super::*;
use crate::dap::bc_debug::{object_header_rows, object_line_shift};
use crate::dap::native_dap::test_support::{run_request_on, test_state, TestState};
use crate::dap::native_dap::ResolvedSource;

fn span(line: u16) -> SourceSpan {
    SourceSpan {
        from: SourcePosition { line, column: 8 },
        to: SourcePosition { line, column: 40 },
    }
}

fn id() -> ObjectId {
    ObjectId {
        object_type: ObjectType::CodeUnit,
        number: 50000,
    }
}

/// The recorded 0-based `line` of the probe codeunit.
fn key(line: u16) -> Option<LineKey> {
    Some(LineKey {
        object_type: 5,
        number: 50000,
        line,
    })
}

fn var(name: &str, value: &str) -> Variable {
    Variable {
        name: name.into(),
        value: value.into(),
        type_name: "Integer".into(),
        ..Variable::default()
    }
}

/// A context for `method` that ran `lines` (0-based), called from `callers`
/// (innermost first, each with its call site line). Lines in `with_vars`
/// carry a local variable.
fn ctx(
    index: usize,
    method: &str,
    callers: &[(&str, u16)],
    lines: &[u16],
    with_vars: &[u16],
) -> MethodContext {
    let mut frames = vec![StackFrame {
        method_name: method.into(),
        id: id(),
        object_name: "Probe".into(),
        statement_span: span(lines[0]),
    }];
    for (m, l) in callers {
        frames.push(StackFrame {
            method_name: (*m).into(),
            id: id(),
            object_name: "Probe".into(),
            statement_span: span(*l),
        });
    }
    MethodContext {
        index,
        id: id(),
        method_name: method.into(),
        frames,
        line_contexts: lines
            .iter()
            .enumerate()
            .map(|(i, l)| LineContext {
                ordinal: i as i32,
                statement_span: span(*l),
                variables: if with_vars.contains(l) {
                    vec![var("Counter", &l.to_string())]
                } else {
                    Vec::new()
                },
                timestamp: (index * 1000 + i * 10) as i64,
            })
            .collect(),
        ..MethodContext::default()
    }
}

/// Main (10, 11, 12) calls Sub (20, 21) from line 11. Other (30, 31) is a
/// second entry method with a variable on line 30.
fn sample() -> Vec<MethodContext> {
    let mut sub = ctx(1, "Sub", &[("Main", 11)], &[20, 21], &[]);
    sub.execution_span.start_time = 1005;
    vec![
        ctx(0, "Main", &[], &[10, 11, 12], &[]),
        sub,
        ctx(2, "Other", &[], &[30, 31], &[30]),
    ]
}

fn at(step: Step) -> (usize, usize) {
    match step {
        Step::Stopped(l) => (l.pos.ctx, l.pos.line),
        Step::Ended => panic!("replay ended"),
    }
}

#[test]
fn calls_are_linked_to_their_call_site() {
    let e = Engine::new(&sample());
    assert_eq!(
        e.stack(Pos { ctx: 1, line: 1 }),
        vec![Pos { ctx: 0, line: 1 }, Pos { ctx: 1, line: 1 }]
    );
    assert_eq!(
        e.stack(Pos { ctx: 2, line: 0 }),
        vec![Pos { ctx: 2, line: 0 }]
    );
}

#[test]
fn without_breakpoints_the_walk_starts_at_the_first_statement() {
    let mut e = Engine::new(&[ctx(0, "Main", &[], &[10, 11], &[])]);
    let Step::Stopped(l) = e.start() else {
        panic!("no stop")
    };
    assert!(l.start_over);
    assert_eq!(l.pos, Pos { ctx: 0, line: 0 });
    assert_eq!(at(e.next()), (0, 1));
    // The last statement of context 0 ends the replay.
    assert_eq!(e.next(), Step::Ended);
}

#[test]
fn start_runs_to_the_first_snappoint_and_continue_ends() {
    let mut e = Engine::new(&sample());
    assert_eq!(e.snappoints().len(), 1);
    assert_eq!(at(e.start()), (2, 0));
    assert_eq!(e.cont(), Step::Ended);
}

#[test]
fn next_steps_over_calls_and_step_in_out_walk_through_them() {
    let mut e = Engine::new(&sample());
    e.start_over();
    assert_eq!(at(e.next()), (0, 1));
    assert_eq!(at(e.step_in()), (1, 0));
    assert_eq!(at(e.next()), (1, 1));
    // Leaving the callee goes to the statement after the call.
    assert_eq!(at(e.step_out()), (0, 2));
    assert_eq!(e.next(), Step::Ended);

    // next over the call site does not enter the callee.
    let mut e = Engine::new(&sample());
    e.start_over();
    e.next();
    assert_eq!(at(e.next()), (0, 2));
}

#[test]
fn next_off_the_end_of_a_later_entry_method_starts_over() {
    let mut e = Engine::new(&sample());
    assert_eq!(at(e.start()), (2, 0));
    assert_eq!(at(e.next()), (2, 1));
    let Step::Stopped(l) = e.next() else {
        panic!("no restart")
    };
    assert!(l.start_over);
    assert_eq!(l.pos, Pos { ctx: 0, line: 0 });
}

#[test]
fn step_out_of_a_callee_that_ends_its_caller_returns_further() {
    let mut e = Engine::new(&sample());
    e.start_over();
    e.next();
    e.step_in();
    e.next();
    // Callee's last statement: next returns to the caller's following statement.
    assert_eq!(at(e.next()), (0, 2));
}

#[test]
fn step_in_without_a_call_stays_on_the_statement() {
    let mut e = Engine::new(&sample());
    e.start_over();
    assert_eq!(at(e.step_in()), (0, 0));
    assert_eq!(at(e.step_in()), (0, 0));
}

#[test]
fn step_in_without_a_call_in_the_last_context_ends() {
    let mut e = Engine::new(&sample());
    e.start_over();
    // The last context has no later context to hold a callee.
    let mut e2 = Engine::new(&sample()[2..]);
    e2.start_over();
    assert!(matches!(e2.step_in(), Step::Ended));
    assert_eq!(at(e.step_in()), (0, 0));
}

#[test]
fn user_breakpoints_stop_continue_once_per_occurrence() {
    // Line 11 runs in two contexts.
    let ctxs = vec![
        ctx(0, "Main", &[], &[10, 11], &[]),
        ctx(1, "Main", &[], &[10, 11], &[]),
    ];
    let mut e = Engine::new(&ctxs);
    let r = e.set_user_breakpoints("a.al", &[key(11), key(98)]);
    assert!(r[0].verified);
    assert!(!r[1].verified);
    assert_eq!(at(e.start()), (0, 1));
    assert_eq!(at(e.cont()), (1, 1));
    assert_eq!(e.cont(), Step::Ended);
}

#[test]
fn a_breakpoint_set_late_ignores_statements_already_passed() {
    let ctxs = vec![
        ctx(0, "Main", &[], &[10, 11], &[]),
        ctx(1, "Main", &[], &[10, 11], &[]),
    ];
    let mut e = Engine::new(&ctxs);
    e.start();
    e.next();
    e.set_user_breakpoints("a.al", &[key(10)]);
    // Line 10 was passed in context 0, so only context 1 is left.
    assert_eq!(at(e.cont()), (1, 0));
}

#[test]
fn an_exception_statement_is_a_snappoint_and_flagged() {
    let mut c = ctx(0, "Main", &[], &[10, 11, 12], &[]);
    c.exception = Some(ExceptionContext {
        message: "Boom".into(),
        line_number: 1,
        statement_span: span(11),
    });
    let mut e = Engine::new(&[c]);
    let Step::Stopped(l) = e.start() else {
        panic!("no stop")
    };
    assert!(l.exception);
    assert_eq!(l.pos, Pos { ctx: 0, line: 1 });
}

// ---------------------------------------------------------------------------
// Session on a synthetic archive
// ---------------------------------------------------------------------------

fn archive() -> SnapshotArchive {
    let mut sources = HashMap::new();
    sources.insert((ObjectType::CodeUnit, 50000), "// source\n".to_string());
    SnapshotArchive::from_parts(
        FormatVersion {
            major: 3,
            minor: 0,
            build: 0,
            revision: 0,
        },
        sample(),
        sources,
    )
}

fn no_resolve(_: &str, _: i64) -> Option<ResolvedObject> {
    None
}

struct Probe {
    s: ReplaySession,
    seq: AtomicU64,
}

impl Probe {
    fn new() -> Self {
        let a = archive();
        let root = PathBuf::from("/cache/snapshot-sources");
        let mut files = HashMap::new();
        files.insert(
            (ObjectType::CodeUnit, 50000),
            root.join("z").join("CodeUnit%50000.al"),
        );
        Probe {
            s: ReplaySession::new(a, files, root),
            seq: AtomicU64::new(1),
        }
    }

    fn req(&mut self, command: &str, args: Value) -> Vec<Value> {
        self.s
            .handle(&self.seq, 1, command, &args, &no_resolve)
            .expect("handled")
            .messages
    }
}

fn events<'a>(msgs: &'a [Value], name: &str) -> Vec<&'a Value> {
    msgs.iter()
        .filter(|m| m["event"] == name)
        .collect::<Vec<_>>()
}

#[test]
fn stack_trace_with_huge_levels_does_not_panic() {
    let mut p = Probe::new();
    p.req("configurationDone", json!({}));
    let st = p.req("stackTrace", json!({"startFrame": 1, "levels": u64::MAX}));
    assert_eq!(st[0]["success"], true, "{st:?}");
    let total = st[0]["body"]["totalFrames"].as_u64().unwrap();
    assert_eq!(total, 1);
    let frames = st[0]["body"]["stackFrames"].as_array().unwrap();
    assert_eq!(frames.len() as u64, total - 1);
}

#[test]
fn configuration_done_runs_to_the_first_snappoint() {
    let mut p = Probe::new();
    let m = p.req("configurationDone", json!({}));
    assert_eq!(m[0]["success"], true);
    let stopped = events(&m, "stopped");
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0]["body"]["reason"], "step");
    let st = p.req("stackTrace", json!({"threadId": 1}));
    let f = &st[0]["body"]["stackFrames"][0];
    assert_eq!(f["name"], "Other");
    assert_eq!(f["line"], 31);
    assert_eq!(f["column"], 9);
    assert_eq!(f["source"]["name"], "Probe");
    assert_eq!(st[0]["body"]["totalFrames"], 1);
}

#[test]
fn scopes_and_variables_follow_the_oracle_shape() {
    let mut p = Probe::new();
    p.req("configurationDone", json!({}));
    let sc = p.req("scopes", json!({"frameId": 0}));
    let scopes = &sc[0]["body"]["scopes"];
    assert_eq!(scopes[0]["name"], "Globals");
    assert_eq!(scopes[0]["variablesReference"], 65536);
    assert_eq!(scopes[1]["name"], "Locals");
    assert_eq!(scopes[1]["variablesReference"], 131072);
    assert_eq!(scopes[2]["name"], "Database Statistics");
    assert_eq!(scopes[2]["variablesReference"], 196608);
    let v = p.req("variables", json!({"variablesReference": 131072}));
    assert_eq!(v[0]["body"]["variables"][0]["name"], "Counter");
    assert_eq!(v[0]["body"]["variables"][0]["value"], "30");
    // Next lands on a statement without variables.
    p.req("next", json!({}));
    let v = p.req("variables", json!({"variablesReference": 131072}));
    assert_eq!(v[0]["body"]["variables"][0]["name"], "EmptyNodeMessage");
    assert_eq!(
        v[0]["body"]["variables"][0]["value"],
        "Variable information is only available on snappoints."
    );
    let v = p.req("variables", json!({"variablesReference": 196608}));
    assert_eq!(v[0]["body"]["variables"].as_array().unwrap().len(), 0);
}

#[test]
fn nested_records_get_handles_from_262144() {
    let mut c = ctx(0, "Main", &[], &[10], &[]);
    c.line_contexts[0].variables = vec![Variable {
        name: "Rec".into(),
        value: "Order".into(),
        type_name: "Table X (1)".into(),
        has_children: true,
        children: vec![Variable {
            name: "Fields".into(),
            value: "Count = 1".into(),
            has_children: true,
            children: vec![var("No.", "1")],
            ..Variable::default()
        }],
    }];
    let a = SnapshotArchive::from_parts(
        FormatVersion {
            major: 3,
            minor: 0,
            build: 0,
            revision: 0,
        },
        vec![c],
        HashMap::new(),
    );
    let mut s = ReplaySession::new(a, HashMap::new(), PathBuf::from("/x"));
    let seq = AtomicU64::new(1);
    let mut req =
        |cmd: &str, args: Value| s.handle(&seq, 1, cmd, &args, &no_resolve).unwrap().messages;
    req("configurationDone", json!({}));
    let v = req("variables", json!({"variablesReference": 131072}));
    assert_eq!(v[0]["body"]["variables"][0]["variablesReference"], 262144);
    let v = req("variables", json!({"variablesReference": 262144}));
    assert_eq!(v[0]["body"]["variables"][0]["name"], "Fields");
    assert_eq!(v[0]["body"]["variables"][0]["variablesReference"], 262145);
    let v = req("variables", json!({"variablesReference": 262145}));
    assert_eq!(v[0]["body"]["variables"][0]["name"], "No.");
    let e = req("evaluate", json!({"expression": "rec"}));
    assert_eq!(e[0]["body"]["result"], "Order");
}

#[test]
fn the_end_sends_output_then_terminated_and_nothing_after() {
    let mut p = Probe::new();
    p.req("configurationDone", json!({}));
    let m = p.req("continue", json!({}));
    assert_eq!(m[0]["body"]["allThreadsContinued"], true);
    let out = events(&m, "output");
    assert_eq!(out[0]["body"]["output"], "No more frames are available.\n");
    assert_eq!(m.last().unwrap()["event"], "terminated");
    assert!(events(&m, "stopped").is_empty());
    let st = p.req("stackTrace", json!({}));
    assert_eq!(st[0]["body"]["stackFrames"].as_array().unwrap().len(), 0);
}

#[test]
fn snappoint_event_lines_are_zero_based() {
    let p = Probe::new();
    let e = p.s.snappoints_event(&p.seq);
    let b = &e["body"]["breakpoints"][0];
    assert_eq!(e["event"], "al/updateSnappointsEvent");
    assert_eq!(b["line"], 30);
    assert_eq!(b["source"]["name"], "CodeUnit%50000");
    assert_eq!(b["id"], 268_439_396);
}

#[test]
fn breakpoints_in_snapshot_sources_map_back_by_registered_path() {
    let mut p = Probe::new();
    let path = "/cache/snapshot-sources/z/CodeUnit%50000.al";
    let m = p.req(
        "setBreakpoints",
        json!({"source": {"path": path}, "breakpoints": [{"line": 12}, {"line": 40}]}),
    );
    let b = &m[0]["body"]["breakpoints"];
    assert_eq!(b[0]["verified"], true);
    assert_eq!(b[0]["id"], 268_439_397);
    assert_eq!(b[1]["verified"], false);
    assert_eq!(b[1]["id"], 0);
}

#[test]
fn generated_dependency_breakpoints_require_the_registered_path() {
    let mut p = Probe::new();
    let path = "/packages/App A/Probe.al";
    p.s.files.insert((ObjectType::CodeUnit, 50000), path.into());
    for (source, expected) in [(path, true), ("/packages/App B/Probe.al", false)] {
        let m = p.req(
            "setBreakpoints",
            json!({"source": {"path": source}, "breakpoints": [{"line": 12}]}),
        );
        assert_eq!(m[0]["body"]["breakpoints"][0]["verified"], expected);
    }
}

#[test]
fn breakpoints_elsewhere_go_through_the_workspace_resolver() {
    let mut p = Probe::new();
    let resolve = |path: &str, _l: i64| {
        (path == "/ws/Probe.al").then_some(ResolvedObject {
            object_type: 5,
            object_id: 50000,
            line_shift: 0,
        })
    };
    let r =
        p.s.handle(
            &p.seq,
            1,
            "setBreakpoints",
            &json!({"source": {"path": "/ws/Probe.al"}, "breakpoints": [{"line": 11}]}),
            &resolve,
        )
        .unwrap();
    assert_eq!(r.messages[0]["body"]["breakpoints"][0]["verified"], true);
}

#[test]
fn an_exception_stop_names_the_message_and_fills_alexception() {
    let mut c = ctx(0, "Main", &[], &[10, 11], &[]);
    c.exception = Some(ExceptionContext {
        message: "Boom".into(),
        line_number: 1,
        statement_span: span(11),
    });
    let a = SnapshotArchive::from_parts(
        FormatVersion {
            major: 3,
            minor: 0,
            build: 0,
            revision: 0,
        },
        vec![c],
        HashMap::new(),
    );
    let mut s = ReplaySession::new(a, HashMap::new(), PathBuf::from("/x"));
    let seq = AtomicU64::new(1);
    let m = s
        .handle(&seq, 1, "configurationDone", &json!({}), &no_resolve)
        .unwrap()
        .messages;
    let stopped = events(&m, "stopped");
    assert_eq!(stopped[0]["body"]["reason"], "exception");
    assert!(stopped[0]["body"].get("text").is_none());
    assert!(stopped[0]["body"].get("description").is_none());
    let v = s
        .handle(
            &seq,
            1,
            "variables",
            &json!({"variablesReference": 131072}),
            &no_resolve,
        )
        .unwrap()
        .messages;
    assert_eq!(v[0]["body"]["variables"][0]["name"], "_ALException");
    assert_eq!(v[0]["body"]["variables"][0]["value"], "Boom");
}

#[test]
fn disconnect_ends_the_replay() {
    let mut p = Probe::new();
    p.req("configurationDone", json!({}));
    let r =
        p.s.handle(&p.seq, 1, "disconnect", &json!({}), &no_resolve)
            .unwrap();
    assert!(r.done);
    assert_eq!(r.messages.last().unwrap()["event"], "terminated");
}

// ---------------------------------------------------------------------------
// Sources and launch
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sources_are_written_read_only_and_a_planted_link_is_not_followed() {
    let dir = tempfile::tempdir().unwrap();
    let victim = dir.path().join("victim.txt");
    std::fs::write(&victim, "keep").unwrap();
    let snap = dir.path().join("snap");
    std::fs::create_dir_all(&snap).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&victim, snap.join("CodeUnit%50000.al")).unwrap();
    let (files, warnings) = sources::write_sources(&snap, &archive()).await.unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let path = &files[&(ObjectType::CodeUnit, 50000)];
    assert_eq!(std::fs::read_to_string(path).unwrap(), "// source\n");
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::symlink_metadata(path).unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o444);
    }
    // A second replay overwrites the read-only file.
    sources::write_sources(&snap, &archive()).await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn sources_dir_that_is_a_symlink_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    let link = dir.path().join("link");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let err = match sources::write_sources(&link, &archive()).await {
        Ok(_) => panic!("a symbolic link was accepted as the sources folder"),
        Err(e) => e,
    };
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(std::fs::read_dir(&real).unwrap().count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn sources_dir_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let sources_dir = dir.path().join("new").join("sources");
    sources::write_sources(&sources_dir, &archive())
        .await
        .unwrap();
    let mode = std::fs::metadata(&sources_dir)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o077, 0, "mode is {mode:o}");
}

#[tokio::test]
async fn launch_with_a_missing_zip_fails_without_compiling() {
    let st = test_state();
    let (_, frames) = run_request_on(
        &st,
        "launch",
        json!({"snapshotFileName": "/nonexistent/none.zip"}),
    )
    .await;
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["success"], false);
    assert!(frames[0]["message"]
        .as_str()
        .unwrap()
        .contains("Cannot read snapshot"));
}

#[test]
fn a_relative_snapshot_file_name_resolves_against_the_project_root() {
    let root = Path::new("/work/proj");
    assert_eq!(
        snapshot_zip_path(root, ".snapshots/a.zip"),
        PathBuf::from("/work/proj/.snapshots/a.zip")
    );
    assert_eq!(
        snapshot_zip_path(root, "/abs/b.zip"),
        PathBuf::from("/abs/b.zip")
    );
}

#[tokio::test]
async fn a_relative_snapshot_file_name_is_read_from_the_project_root() {
    let project = tempfile::tempdir().unwrap();
    let mut st = test_state();
    st.project_root = project.path().display().to_string();
    let (_, frames) = run_request_on(
        &st,
        "launch",
        json!({"snapshotFileName": ".snapshots/none.zip"}),
    )
    .await;
    assert_eq!(frames[0]["success"], false);
    let message = frames[0]["message"].as_str().unwrap();
    let expected = project.path().join(".snapshots/none.zip");
    assert!(
        message.contains(&expected.display().to_string()),
        "{message}"
    );
}

// ---------------------------------------------------------------------------
// Parity with Microsoft's adapter (needs AL_SNAPSHOT_PARITY_ZIP)
// ---------------------------------------------------------------------------

fn read_json(path: &std::path::Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

async fn send(st: &TestState, cmd: &str, args: Value) -> Vec<Value> {
    run_request_on(st, cmd, args).await.1
}

/// Variables of a reference as (name, value, type, children) down to `depth`
/// levels, in the shape of the golden files.
async fn tree(st: &TestState, reference: i64, depth: usize) -> Vec<Value> {
    let r = send(st, "variables", json!({"variablesReference": reference})).await;
    let mut out = Vec::new();
    for v in r[0]["body"]["variables"].as_array().unwrap() {
        let mut j = json!({
            "name": v["name"],
            "value": v["value"],
            "type": v.get("type").cloned().unwrap_or(json!("")),
        });
        let child = v["variablesReference"].as_i64().unwrap();
        if depth > 1 && child != 0 {
            j["children"] = Value::Array(Box::pin(tree(st, child, depth - 1)).await);
        }
        out.push(j);
    }
    out
}

/// Differences between ours and the golden tree, to `depth` levels.
fn diff_tree(path: &str, ours: &[Value], golden: &[Value], depth: usize, out: &mut Vec<String>) {
    if ours.len() != golden.len() {
        out.push(format!(
            "{path}: {} children vs golden {}",
            ours.len(),
            golden.len()
        ));
        return;
    }
    for (o, g) in ours.iter().zip(golden) {
        let here = format!("{path}/{}", g["name"].as_str().unwrap_or("?"));
        for k in ["name", "value", "type"] {
            let gv = g.get(k).cloned().unwrap_or(json!(""));
            if o[k] != gv {
                out.push(format!("{here} {k}: ours {} vs golden {}", o[k], gv));
            }
        }
        if depth > 1 {
            let oc = o
                .get("children")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let gc = g
                .get("children")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            diff_tree(&here, &oc, &gc, depth - 1, out);
        }
    }
}

/// What the variables of one stop are compared with.
#[derive(Debug, PartialEq)]
struct ExpectedVariables<'a> {
    /// The Globals and Locals the host showed at this stop, one level deep.
    host: Option<(&'a Value, &'a Value)>,
    /// The number of the snapshot sample in the host's variable dump.
    sample: Option<usize>,
}

/// A user breakpoint can add a stop absent from the continue-only dump.
/// Match the host frames independently of our variable contents, so an
/// unexpected EmptyNodeMessage cannot suppress a comparison.
fn added_breakpoint_stop(bp: &Value, stop: &Value, sample: Option<&Value>) -> bool {
    let frame = &stop["frames"][0];
    bp.is_object()
        && frame["line"] == bp["line"]
        && frame["sourcePath"] == bp["path"]
        && !sample.is_some_and(|g| {
            let top = &g["frames"][0];
            top["line"] == frame["line"] && top["name"] == frame["name"]
        })
}

/// A stop after `configurationDone` or `continue` is the next sample of the
/// dump, whether or not the oracle also recorded the host's variables there.
/// A step can stay on the sample it started from, so it is compared only with
/// the host's own variables, when the oracle recorded them.
fn expected_variables<'a>(
    op: &str,
    host_stop: &'a Value,
    samples_seen: &mut usize,
    extra_breakpoint: bool,
) -> ExpectedVariables<'a> {
    let scope = |name: &str| {
        host_stop["scopes"]
            .as_array()?
            .iter()
            .find(|s| s["name"] == name)
            .and_then(|s| s.get("variables"))
            .filter(|v| v.is_array())
    };
    let host = scope("Globals").zip(scope("Locals"));
    let sample = (!extra_breakpoint && matches!(op, "configurationDone" | "continue")).then(|| {
        *samples_seen += 1;
        *samples_seen
    });
    ExpectedVariables { host, sample }
}

/// Differences between our first level of variables and the host's. The
/// oracle keeps the first 80 characters of a value.
fn diff_host_scope(path: &str, ours: &[Value], host: &Value, out: &mut Vec<String>) {
    let host = host.as_array().map(Vec::as_slice).unwrap_or_default();
    if ours.len() != host.len() {
        out.push(format!(
            "{path}: {} variables vs host {}",
            ours.len(),
            host.len()
        ));
        return;
    }
    for (o, h) in ours.iter().zip(host) {
        let here = format!("{path}/{}", h["name"].as_str().unwrap_or("?"));
        let value: String = o["value"].as_str().unwrap_or("").chars().take(80).collect();
        let ours = [o["name"].clone(), json!(value), o["type"].clone()];
        for (k, ours) in ["name", "value", "type"].into_iter().zip(ours) {
            let theirs = h.get(k).cloned().unwrap_or(json!(""));
            if ours != theirs {
                out.push(format!("{here} {k}: ours {ours} vs host {theirs}"));
            }
        }
    }
}

/// The file the adapter wrote for the object that `file_name` (`Page%42.al`)
/// names. The launch reply's snappoints event gives its path. An object
/// without a snappoint is looked up in the folder of one that has.
fn adapter_source(launch: &[Value], file_name: &str) -> std::result::Result<PathBuf, String> {
    let object = sources::object_of_file_name(file_name)
        .ok_or_else(|| format!("{file_name} does not name an object"))?;
    let returned: Vec<PathBuf> = launch
        .iter()
        .filter(|m| m["event"] == "al/updateSnappointsEvent")
        .flat_map(|m| m["body"]["breakpoints"].as_array().unwrap())
        .filter_map(|b| b["source"]["path"].as_str())
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect();
    let path = returned
        .iter()
        .find(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            sources::object_of_file_name(&name) == Some(object)
        })
        .cloned()
        .or_else(|| Some(returned.first()?.with_file_name(file_name)))
        .ok_or_else(|| format!("the adapter returned no source, wanted {file_name}"))?;
    if path.is_file() {
        Ok(path)
    } else {
        Err(format!("{} does not exist", path.display()))
    }
}

/// Set the breakpoint of an oracle's `bpSetup` in the file our adapter wrote
/// for that object, and compare the answer with the host's.
async fn set_host_breakpoint(st: &TestState, launch: &[Value], bp: &Value) -> Vec<String> {
    let host_path = bp["path"].as_str().unwrap();
    // The host sets a breakpoint on a decompiled `al-preview://` copy when the
    // zip has no source. We write no file for that object.
    if host_path.starts_with("al-preview://") {
        return Vec::new();
    }
    let path = match adapter_source(launch, host_path.rsplit('/').next().unwrap()) {
        Ok(path) => path,
        Err(error) => return vec![format!("breakpoint source: {error}")],
    };
    let r = send(
        st,
        "setBreakpoints",
        json!({"source": {"path": path}, "breakpoints": [{"line": bp["line"]}]}),
    )
    .await;
    let want = &bp["response"]["body"]["breakpoints"][0]["verified"];
    let ours = &r[0]["body"]["breakpoints"][0]["verified"];
    if ours == want {
        Vec::new()
    } else {
        vec![format!("breakpoint verified: ours {ours} vs host {want}")]
    }
}

/// Compare our replay of `zip` with the host oracle trace `oracle`. The host's
/// variable dump `golden-<zip8>*.json` is looked up in `golden_dir`.
async fn parity_run(
    zip: &std::path::Path,
    oracle: &Value,
    golden_dir: &std::path::Path,
) -> Vec<String> {
    let zip_name = oracle["zip"].as_str().unwrap().to_string();
    let zip8 = &zip_name[..8];
    let golden = std::fs::read_dir(golden_dir)
        .unwrap()
        .flatten()
        .find(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with(&format!("golden-{zip8}")) && n.ends_with(".json")
        })
        .map(|e| read_json(&e.path()))
        .expect("golden file");
    let sources = tempfile::tempdir().unwrap();
    let mut st = test_state();
    st.replay = ReplayState::new(sources.path().to_path_buf());

    send(&st, "initialize", json!({"adapterID": "al"})).await;
    let launch = send(
        &st,
        "launch",
        json!({"snapshotFileName": zip, "request": "launch"}),
    )
    .await;
    let mut diffs = Vec::new();
    assert_eq!(launch[0]["success"], true, "launch: {launch:?}");
    // The oracle's snappoint event.
    let ours: Vec<i64> = launch[1]["body"]["breakpoints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["line"].as_i64().unwrap())
        .collect();
    let theirs: Vec<i64> = oracle["snappointEvents"][0]["breakpoints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["line"].as_i64().unwrap())
        .collect();
    if ours != theirs {
        diffs.push(format!("snappoint lines: ours {ours:?} vs host {theirs:?}"));
    }
    if let Some(bp) = oracle.get("bpSetup").filter(|bp| bp.is_object()) {
        diffs.extend(set_host_breakpoint(&st, &launch, bp).await);
    }

    let host_stops = oracle["stops"].as_array().unwrap();
    let mut ops: Vec<String> = vec!["configurationDone".into()];
    ops.extend(
        oracle["ops"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o.as_str().unwrap().to_string()),
    );
    let mut snap_seen = 0usize;
    let mut not_recorded = 0usize;
    let mut deep = 0usize;
    let mut recorded = 0usize;
    let mut n = 0usize;
    let mut ended = false;
    for op in &ops {
        let m = send(&st, op, json!({"threadId": 1})).await;
        let stopped = m.iter().any(|e| e["event"] == "stopped");
        if m.iter().any(|e| e["event"] == "terminated") {
            ended = true;
            break;
        }
        if !stopped {
            diffs.push(format!("stop {}: no stopped event after {op}", n + 1));
            break;
        }
        n += 1;
        let Some(host) = host_stops.get(n - 1) else {
            diffs.push(format!(
                "stop {n}: ours has more stops than host ({})",
                host_stops.len()
            ));
            break;
        };
        let reason = m.iter().find(|e| e["event"] == "stopped").unwrap()["body"]["reason"]
            .as_str()
            .unwrap()
            .to_string();
        if !reason.eq_ignore_ascii_case(host["reason"].as_str().unwrap()) {
            diffs.push(format!(
                "stop {n} reason: ours {reason} vs host {}",
                host["reason"]
            ));
        }
        let body = &m.iter().find(|e| e["event"] == "stopped").unwrap()["body"];
        for k in ["description", "text"] {
            if body.get(k).unwrap_or(&Value::Null) != &host[k] {
                diffs.push(format!(
                    "stop {n} {k}: ours {} vs host {}",
                    body.get(k).unwrap_or(&Value::Null),
                    host[k]
                ));
            }
        }
        let st_r = send(&st, "stackTrace", json!({"threadId": 1})).await;
        let ours = st_r[0]["body"]["stackFrames"].as_array().unwrap().clone();
        let theirs = host["frames"].as_array().unwrap();
        if ours.len() != theirs.len() || st_r[0]["body"]["totalFrames"] != host["totalFrames"] {
            diffs.push(format!(
                "stop {n} frame count: ours {} vs host {}",
                ours.len(),
                theirs.len()
            ));
        }
        for (i, (o, h)) in ours.iter().zip(theirs).enumerate() {
            // The host shows objects of other apps from a decompiled
            // `al-preview://` copy (sourceOrigin External) whose end column is
            // one past the recorded span. We point at the recorded source in
            // the zip instead, so file and end column differ by design there.
            let external = h["sourceOrigin"] == "External";
            for k in ["name", "line", "column", "endLine", "endColumn"] {
                if o[k] != h[k] && !(external && k == "endColumn") {
                    diffs.push(format!(
                        "stop {n} frame {i} {k}: ours {} vs host {}",
                        o[k], h[k]
                    ));
                }
            }
            // The host also names a decompiled package copy for objects that
            // ship no source. We send no source for them unless a package has
            // one, which the test state does not provide.
            if o["source"]["name"] != h["sourceName"] && !(external && o["source"].is_null()) {
                diffs.push(format!(
                    "stop {n} frame {i} source name: ours {} vs host {}",
                    o["source"]["name"], h["sourceName"]
                ));
            }
            let stem = h["sourcePath"]
                .as_str()
                .unwrap()
                .rsplit('/')
                .next()
                .unwrap()
                .to_string();
            if !external && !o["source"]["path"].as_str().unwrap_or("").ends_with(&stem) {
                diffs.push(format!(
                    "stop {n} frame {i} source file: ours {} vs host {stem}",
                    o["source"]["path"]
                ));
            }
        }
        // Variables at snappoints.
        let sc = send(&st, "scopes", json!({"frameId": 0})).await;
        let scopes = sc[0]["body"]["scopes"].as_array().unwrap().clone();
        let globals = tree(&st, scopes[0]["variablesReference"].as_i64().unwrap(), 3).await;
        let locals = tree(&st, scopes[1]["variablesReference"].as_i64().unwrap(), 3).await;
        let gstops = golden["stops"].as_array().unwrap();
        let extra_breakpoint =
            added_breakpoint_stop(&oracle["bpSetup"], host, gstops.get(snap_seen));
        let expected = expected_variables(op, host, &mut snap_seen, extra_breakpoint);
        if let Some((g, l)) = expected.host {
            recorded += 1;
            diff_host_scope(&format!("stop {n} Globals"), &globals, g, &mut diffs);
            diff_host_scope(&format!("stop {n} Locals"), &locals, l, &mut diffs);
        }
        if let Some(k) = expected.sample {
            let Some(g) = gstops.get(k - 1) else {
                diffs.push(format!("stop {n}: snappoint stop {k} has no golden entry"));
                continue;
            };
            deep += 1;
            diff_tree(
                &format!("stop {n} Globals"),
                &globals,
                g["scopes"][0]["variables"].as_array().unwrap(),
                3,
                &mut diffs,
            );
            diff_tree(
                &format!("stop {n} Locals"),
                &locals,
                g["scopes"][1]["variables"].as_array().unwrap(),
                3,
                &mut diffs,
            );
        } else if expected.host.is_none() {
            not_recorded += 1;
        }
    }
    eprintln!("variables: stops={n} deep={deep} host={recorded} NotRecorded={not_recorded}");
    let host_end = oracle["end"]["event"].as_str().unwrap();
    if host_end == "terminated" && !ended {
        diffs.push(format!(
            "end: host terminated after {} stops, ours did not",
            host_stops.len()
        ));
    }
    if host_end == "terminated" && n != host_stops.len() {
        diffs.push(format!("stop count: ours {n} vs host {}", host_stops.len()));
    }
    if host_end != "terminated" && n != host_stops.len() {
        diffs.push(format!(
            "stop count at the cap: ours {n} vs host {}",
            host_stops.len()
        ));
    }
    diffs
}

/// Parity for any zip: `AL_SNAPSHOT_PARITY_ZIP` is the snapshot zip and
/// `AL_SNAPSHOT_PARITY_ORACLE_DIR` holds `oracle-<zip8>-<mode>.json` for the
/// four modes and the host's `golden-<zip8>*.json` variable dump. Skips when
/// either variable is unset.
#[tokio::test]
#[ignore = "needs AL_SNAPSHOT_PARITY_ZIP and AL_SNAPSHOT_PARITY_ORACLE_DIR"]
async fn replay_parity_env_zip() {
    let (Ok(zip), Ok(dir)) = (
        std::env::var("AL_SNAPSHOT_PARITY_ZIP"),
        std::env::var("AL_SNAPSHOT_PARITY_ORACLE_DIR"),
    ) else {
        eprintln!("skipped: AL_SNAPSHOT_PARITY_ZIP or AL_SNAPSHOT_PARITY_ORACLE_DIR is unset");
        return;
    };
    let zip = PathBuf::from(zip);
    let dir = PathBuf::from(dir);
    let zip8: String = zip.file_name().unwrap().to_string_lossy()[..8].to_string();
    let mut failed = Vec::new();
    for mode in ["continue", "next", "stepin", "breakpoint"] {
        let oracle = read_json(&dir.join(format!("oracle-{zip8}-{mode}.json")));
        let diffs = parity_run(&zip, &oracle, &dir).await;
        eprintln!("mode {mode}: {} differences", diffs.len());
        for d in &diffs {
            eprintln!("  {mode}: {d}");
        }
        if !diffs.is_empty() {
            failed.push(mode);
        }
    }
    assert!(failed.is_empty(), "modes with differences: {failed:?}");
}

// ---------------------------------------------------------------------------
// Which file a frame shows
// ---------------------------------------------------------------------------

/// Four objects: Codeunit 50000 and Page 50001 ship source in the zip,
/// Table 27 and Codeunit 60000 do not.
fn sources_archive(codeunit_text: &str) -> SnapshotArchive {
    let mut contexts = Vec::new();
    for (i, (t, n)) in [
        (ObjectType::CodeUnit, 50000),
        (ObjectType::Page, 50001),
        (ObjectType::Table, 27),
        (ObjectType::CodeUnit, 60000),
    ]
    .into_iter()
    .enumerate()
    {
        let mut c = ctx(i, "Main", &[], &[10, 11], &[10]);
        c.id = ObjectId {
            object_type: t,
            number: n,
        };
        c.frames[0].id = c.id;
        contexts.push(c);
    }
    let mut sources = HashMap::new();
    sources.insert((ObjectType::CodeUnit, 50000), codeunit_text.to_string());
    sources.insert((ObjectType::Page, 50001), "page\n".to_string());
    SnapshotArchive::from_parts(
        FormatVersion {
            major: 3,
            minor: 0,
            build: 0,
            revision: 0,
        },
        contexts,
        sources,
    )
}

fn extracted() -> HashMap<(ObjectType, i32), PathBuf> {
    let mut m = HashMap::new();
    m.insert(
        (ObjectType::CodeUnit, 50000),
        PathBuf::from("/cache/z/CodeUnit%50000.al"),
    );
    m.insert(
        (ObjectType::Page, 50001),
        PathBuf::from("/cache/z/Page%50001.al"),
    );
    m
}

fn pick(
    a: &SnapshotArchive,
    workspace: &[((i32, i32), &str)],
    package: &[((i32, i32), &str)],
    workspace_text: &str,
) -> frame_sources::FrameSources {
    let find = |list: &[((i32, i32), &str)], t: i32, n: i32| {
        list.iter()
            .find(|(k, _)| *k == (t, n))
            .map(|(_, p)| PathBuf::from(p))
    };
    frame_sources::choose(
        a,
        &extracted(),
        &|t, n| {
            find(workspace, t, n).map(|path| ResolvedSource {
                path,
                line_shift: 0,
                header_rows: 0,
            })
        },
        &|t, n| find(package, t, n),
        &|_| Some(workspace_text.to_string()),
    )
}

#[test]
fn a_workspace_object_wins_over_the_zip_source() {
    let a = sources_archive("same\n");
    let r = pick(&a, &[((5, 50000), "/ws/Probe.al")], &[], "same\r\n");
    assert_eq!(
        r.files[&(ObjectType::CodeUnit, 50000)],
        PathBuf::from("/ws/Probe.al")
    );
    // The Page has only the zip source.
    assert_eq!(
        r.files[&(ObjectType::Page, 50001)],
        PathBuf::from("/cache/z/Page%50001.al")
    );
    // Same text apart from line endings: no warning for the codeunit.
    assert!(
        r.notices.iter().all(|n| !n.contains("differs")),
        "{:?}",
        r.notices
    );
}

#[test]
fn a_workspace_file_that_differs_from_the_zip_source_warns_once() {
    let a = sources_archive("ran this\n");
    let r = pick(&a, &[((5, 50000), "/ws/Probe.al")], &[], "edited since\n");
    let warnings: Vec<_> = r.notices.iter().filter(|n| n.contains("differs")).collect();
    assert_eq!(warnings.len(), 1, "{:?}", r.notices);
    assert!(warnings[0].contains("/ws/Probe.al"));
    assert!(warnings[0].contains("CodeUnit 50000"));
    assert!(warnings[0].contains("line numbers can be off"));
}

#[test]
fn a_package_source_is_used_when_workspace_and_zip_have_none() {
    let a = sources_archive("x\n");
    let r = pick(&a, &[], &[((1, 27), "/pkg/Table27.al")], "");
    assert_eq!(
        r.files[&(ObjectType::Table, 27)],
        PathBuf::from("/pkg/Table27.al")
    );
    // The zip source still beats the package for objects that have one.
    assert_eq!(
        r.files[&(ObjectType::CodeUnit, 50000)],
        PathBuf::from("/cache/z/CodeUnit%50000.al")
    );
}

#[test]
fn an_object_without_any_source_has_no_file_and_one_notice() {
    let a = sources_archive("x\n");
    let r = pick(&a, &[], &[], "");
    assert!(!r.files.contains_key(&(ObjectType::Table, 27)));
    assert!(!r.files.contains_key(&(ObjectType::CodeUnit, 60000)));
    let table: Vec<_> = r
        .notices
        .iter()
        .filter(|n| n.contains("Table 27"))
        .collect();
    let unit: Vec<_> = r
        .notices
        .iter()
        .filter(|n| n.contains("CodeUnit 60000"))
        .collect();
    assert_eq!((table.len(), unit.len()), (1, 1), "{:?}", r.notices);
    assert!(table[0].contains("No source is available"));
    assert_eq!(r.notices.len(), 2);
}

#[test]
fn stack_frames_and_snappoints_use_the_chosen_file() {
    let a = sources_archive("x\n");
    let r = pick(
        &a,
        &[((5, 50000), "/ws/Probe.al")],
        &[((1, 27), "/pkg/Table27.al")],
        "x\n",
    );
    let mut s = ReplaySession::new(a, r.files, PathBuf::from("/cache"));
    let seq = AtomicU64::new(1);
    let event = s.snappoints_event(&seq);
    let paths: Vec<_> = event["body"]["breakpoints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["source"]["path"].as_str().unwrap().to_string())
        .collect();
    assert!(paths.contains(&"/ws/Probe.al".to_string()), "{paths:?}");
    let mut seen = Vec::new();
    for command in ["configurationDone", "continue", "continue", "continue"] {
        let msgs = s
            .handle(&seq, 1, command, &json!({}), &no_resolve)
            .unwrap()
            .messages;
        if !msgs.iter().any(|m| m["event"] == "stopped") {
            continue;
        }
        let st = s
            .handle(&seq, 2, "stackTrace", &json!({}), &no_resolve)
            .unwrap()
            .messages;
        let frame = &st[0]["body"]["stackFrames"][0];
        seen.push(frame["source"]["path"].as_str().map(str::to_string));
    }
    assert_eq!(
        seen,
        vec![
            Some("/ws/Probe.al".to_string()),
            Some("/cache/z/Page%50001.al".to_string()),
            Some("/pkg/Table27.al".to_string()),
            None,
        ]
    );
}

#[test]
fn same_stem_different_zips_use_different_folders() {
    let first = sources::folder_name(Path::new("/a/snap.zip"), b"first zip");
    let second = sources::folder_name(Path::new("/b/snap.zip"), b"second zip");
    assert_ne!(first, second);
    assert!(first.starts_with("snap-"), "{first}");
}

/// A snapshot of Page 42 that ran rows 1 and 2, with a snappoint on row 1 and
/// `text` as the page's source.
fn page_zip(text: &str) -> Vec<u8> {
    use al_bc::snapshot::archive::test_support as zip;
    let mut page = zip::plain_ctx();
    page.frames = vec![("OnAfterGetRecord", (8, 42), "Sales Order", (1, 8))];
    page.lines = [(0, 1, true), (1, 2, false)]
        .map(|(ordinal, line, vars)| zip::LineSpec {
            ordinal,
            line,
            vars,
        })
        .into();
    zip::make_zip(&[
        ("version", zip::real_version_bytes()),
        ("1.mdc", zip::build_mdc(&page)),
        ("Page%42.al", text.as_bytes().to_vec()),
    ])
}

/// Two archives named `snap.zip` replay one after the other into one sources
/// folder. The host's breakpoint goes into the file of the archive that is
/// replaying and stops there. The other archive's file, and a path built from
/// the zip's name, do not verify.
#[tokio::test]
async fn a_host_breakpoint_uses_the_source_of_the_archive_that_replays() {
    let dir = tempfile::tempdir().unwrap();
    let mut st = test_state();
    let sources = dir.path().join("sources");
    st.replay = ReplayState::new(sources.clone());
    let by_zip_name = sources.join("snap").join("Page%42.al");
    let bp = |verified: bool| {
        json!({
            "path": "/host/snap/Page%42.al",
            "line": 3,
            "response": {"body": {"breakpoints": [{"verified": verified}]}},
        })
    };
    let mut earlier: Option<PathBuf> = None;
    for text in ["page 42 A\n// 2\n// 3\n", "page 42 B\n// 2\n// 3\n"] {
        let folder = dir.path().join(&text[8..9]);
        std::fs::create_dir(&folder).unwrap();
        let zip = folder.join("snap.zip");
        std::fs::write(&zip, page_zip(text)).unwrap();
        let args = json!({"snapshotFileName": zip, "request": "launch"});
        let launch = send(&st, "launch", args).await;
        assert_eq!(launch[0]["success"], true, "{launch:?}");

        let source = adapter_source(&launch, "Page%42.al").unwrap();
        assert_eq!(std::fs::read_to_string(&source).unwrap(), text);
        let nested = source.with_file_name("nested/Page%42.al");
        let alias = source.with_file_name("Page%042.al");
        for other in earlier.iter().chain([&by_zip_name, &nested, &alias]) {
            let r = send(
                &st,
                "setBreakpoints",
                json!({"source": {"path": other}, "breakpoints": [{"line": 3}]}),
            )
            .await;
            let row = &r[0]["body"]["breakpoints"][0];
            assert_eq!(row["verified"], false, "{other:?}");
            assert_eq!(row["source"]["path"], json!(other));
            assert!(row["message"].as_str().unwrap().contains("Cannot resolve"));
        }
        assert_eq!(
            set_host_breakpoint(&st, &launch, &bp(true)).await,
            Vec::<String>::new()
        );
        assert_eq!(set_host_breakpoint(&st, &launch, &bp(false)).await.len(), 1);

        for (op, line) in [("configurationDone", 2), ("continue", 3)] {
            let m = send(&st, op, json!({"threadId": 1})).await;
            assert!(m.iter().any(|e| e["event"] == "stopped"), "{op}: {m:?}");
            let stack = send(&st, "stackTrace", json!({"threadId": 1})).await;
            let top = &stack[0]["body"]["stackFrames"][0];
            assert_eq!(top["line"], line, "{op}");
            assert_eq!(top["source"]["path"], json!(source), "{op}");
        }
        earlier = Some(source);
    }
}

/// The parity run reports a breakpoint whose file the adapter did not write.
#[test]
fn a_source_the_adapter_did_not_write_is_an_error() {
    let event = |path: &str| {
        json!({"event": "al/updateSnappointsEvent",
               "body": {"breakpoints": [{"source": {"path": path}}]}})
    };
    for (path, name, expected) in [
        ("", "Page%42.al", "returned no source"),
        ("/missing/Page%42.al", "Page%42.al", "does not exist"),
        ("/missing/Page%43.al", "Page%42.al", "does not exist"),
        (
            "/missing/Page%42.al",
            "notes.txt",
            "does not name an object",
        ),
    ] {
        let error = adapter_source(&[event(path)], name).unwrap_err();
        assert!(error.contains(expected), "{path}: {error}");
    }
}

#[test]
fn a_breakpoint_only_adds_a_stop_away_from_the_next_sample() {
    let bp = json!({"path": "Page%42.al", "line": 7});
    let stop = json!({"frames": [{"sourcePath": "Page%42.al", "line": 7, "name": "Main"}]});
    let next = json!({"frames": [{"line": 8, "name": "Main"}]});
    assert!(added_breakpoint_stop(&bp, &stop, Some(&next)));
    assert!(added_breakpoint_stop(&bp, &stop, None));
    assert!(!added_breakpoint_stop(&bp, &stop, Some(&stop)));
    assert!(!added_breakpoint_stop(&Value::Null, &stop, None));
}

/// Step In can stay on the sample it started
/// from, as Microsoft's adapter showed on a real capture with two samples of
/// one line. Only `configurationDone` and `continue` move to the next sample
/// of the dump, also where the oracle recorded the host's variables, so a
/// trace that mixes recorded and unrecorded stops keeps its sample numbers.
#[test]
fn a_step_is_compared_with_the_host_and_not_with_the_next_sample() {
    let bare = json!({"scopes": [{"name": "Globals"}, {"name": "Locals"}]});
    let recorded = json!({"scopes": [
        {"name": "Globals", "variables": [{"name": "Rec", "value": "'10000'", "type": "Record"}]},
        {"name": "Locals", "variables": []},
        {"name": "Database Statistics"},
    ]});
    let mut seen = 0;
    let picks: Vec<_> = [
        ("configurationDone", &bare),
        ("stepIn", &bare),
        ("stepIn", &recorded),
        ("continue", &recorded),
        ("next", &bare),
        ("continue", &bare),
    ]
    .into_iter()
    .map(|(op, stop)| {
        let e = expected_variables(op, stop, &mut seen, false);
        (e.host.is_some(), e.sample)
    })
    .collect();
    assert_eq!(
        picks,
        [
            (false, Some(1)),
            (false, None),
            (true, None),
            (true, Some(2)),
            (false, None),
            (false, Some(3)),
        ]
    );

    assert_eq!(seen, 3);
    let extra = expected_variables("continue", &bare, &mut seen, true);
    assert_eq!(
        extra,
        ExpectedVariables {
            host: None,
            sample: None
        }
    );
    assert_eq!(seen, 3);

    let mut seen = 0;
    let (globals, locals) = expected_variables("stepIn", &recorded, &mut seen, false)
        .host
        .unwrap();
    let rec = |value: &str| json!([{"name": "Rec", "value": value, "type": "Record"}]);
    let mut d = Vec::new();
    diff_host_scope(
        "stop 2 Globals",
        rec("'10000'").as_array().unwrap(),
        globals,
        &mut d,
    );
    diff_host_scope("stop 2 Locals", &[], locals, &mut d);
    assert!(d.is_empty(), "{d:?}");
    diff_host_scope(
        "stop 2 Globals",
        rec("'20000'").as_array().unwrap(),
        globals,
        &mut d,
    );
    assert_eq!(
        d,
        ["stop 2 Globals/Rec value: ours \"'20000'\" vs host \"'10000'\""]
    );

    let long = "x".repeat(120);
    let host = json!([{"name": "Text", "value": "x".repeat(80), "type": "Text"}]);
    let mut d = Vec::new();
    diff_host_scope(
        "stop 1 Locals",
        &[json!({"name": "Text", "value": long, "type": "Text"})],
        &host,
        &mut d,
    );
    assert!(d.is_empty(), "the host keeps 80 characters: {d:?}");
}

#[test]
fn same_zip_reuses_its_folder() {
    let once = sources::folder_name(Path::new("/a/snap.zip"), b"zip bytes");
    let again = sources::folder_name(Path::new("/a/snap.zip"), b"zip bytes");
    assert_eq!(once, again);
    assert_eq!(once.len(), "snap-".len() + 16, "{once}");
}

// ---------------------------------------------------------------------------
// Two objects in one workspace file
// ---------------------------------------------------------------------------

/// Rows of `/ws/Snap.al`: First is rows 0-6, row 7 is blank, Second is rows
/// 8-14. BC counts Second's lines from row 7, the row after First closes.
const TWO_OBJECTS: &str = "codeunit 74610 First\n{\n    procedure A()\n    begin\n        x := 1;\n    end;\n}\n\ncodeunit 74611 Second\n{\n    procedure B()\n    begin\n        y := 2;\n    end;\n}\n";
const SECOND_SHIFT: i64 = -7;
const SNAP_FILE: &str = "/ws/Snap.al";

fn codeunit(number: i32) -> ObjectId {
    ObjectId {
        object_type: ObjectType::CodeUnit,
        number,
    }
}

/// The unit of rows `from..to` of [`TWO_OBJECTS`] as the zip ships it, with
/// CRLF line ends.
fn zip_unit(from: usize, to: usize) -> String {
    TWO_OBJECTS
        .lines()
        .skip(from)
        .take(to - from)
        .map(|l| format!("{l}\r\n"))
        .collect()
}

/// First runs `x := 1` (row 4, recorded as 4). Second runs `y := 2` (row
/// 12, recorded as 5 in its own unit). Both lines are snappoints.
fn two_objects_archive() -> SnapshotArchive {
    let mut first = ctx(0, "A", &[], &[4], &[4]);
    first.id = codeunit(74610);
    first.frames[0].id = first.id;
    let mut second = ctx(1, "B", &[], &[5], &[5]);
    second.id = codeunit(74611);
    second.frames[0].id = second.id;
    second.execution_span.start_time = 2000;
    let mut sources = HashMap::new();
    sources.insert((ObjectType::CodeUnit, 74610), zip_unit(0, 7));
    sources.insert((ObjectType::CodeUnit, 74611), zip_unit(7, 15));
    SnapshotArchive::from_parts(
        FormatVersion {
            major: 3,
            minor: 0,
            build: 0,
            revision: 0,
        },
        vec![first, second],
        sources,
    )
}

fn snap_source(_t: i32, n: i32) -> Option<ResolvedSource> {
    let line_shift = match n {
        74610 => 0,
        74611 => SECOND_SHIFT,
        _ => return None,
    };
    Some(ResolvedSource {
        path: PathBuf::from(SNAP_FILE),
        line_shift,
        header_rows: 0,
    })
}

/// The object of a 1-based line of the workspace file: First up to line 8,
/// Second from line 9.
fn snap_object(path: &str, line: i64) -> Option<ResolvedObject> {
    (path == SNAP_FILE).then(|| {
        let (object_id, line_shift) = if line < 9 {
            (74610, 0)
        } else {
            (74611, SECOND_SHIFT)
        };
        ResolvedObject {
            object_type: 5,
            object_id,
            line_shift,
        }
    })
}

fn choose_two_objects(workspace_text: &str) -> frame_sources::FrameSources {
    let a = two_objects_archive();
    frame_sources::choose(&a, &HashMap::new(), &snap_source, &|_, _| None, &|_| {
        Some(workspace_text.to_string())
    })
}

fn two_objects_session() -> ReplaySession {
    let chosen = choose_two_objects(TWO_OBJECTS);
    ReplaySession::new(two_objects_archive(), chosen.files, PathBuf::from("/cache"))
        .with_line_shifts(chosen.shifts)
}

#[test]
fn a_stop_in_the_second_object_of_a_file_shows_its_file_line() {
    let mut s = two_objects_session();
    let seq = AtomicU64::new(1);
    let mut lines = Vec::new();
    for command in ["configurationDone", "continue"] {
        s.handle(&seq, 1, command, &json!({}), &no_resolve).unwrap();
        let st = s
            .handle(&seq, 2, "stackTrace", &json!({}), &no_resolve)
            .unwrap()
            .messages;
        let frame = &st[0]["body"]["stackFrames"][0];
        assert_eq!(frame["source"]["path"], SNAP_FILE);
        lines.push((frame["line"].clone(), frame["endLine"].clone()));
    }
    // `x := 1` is file line 5, `y := 2` is file line 13.
    assert_eq!(lines, vec![(json!(5), json!(5)), (json!(13), json!(13))]);
}

#[test]
fn a_shared_file_without_a_line_resolver_never_picks_an_arbitrary_object() {
    let mut s = two_objects_session();
    // Each possible first entry in the map would verify one of these lines.
    let body = s.set_breakpoints(SNAP_FILE, &[5, 13], &no_resolve);
    for row in body["breakpoints"].as_array().unwrap() {
        assert_eq!(row["verified"], false);
        assert_eq!(row["id"], 0);
        assert!(row["message"].as_str().unwrap().contains("unique object"));
    }
}

#[test]
fn breakpoints_in_two_objects_of_one_file_are_both_verified() {
    let mut s = two_objects_session();
    let seq = AtomicU64::new(1);
    let m = s
        .handle(
            &seq,
            1,
            "setBreakpoints",
            &json!({"source": {"path": SNAP_FILE}, "breakpoints": [{"line": 5}, {"line": 13}]}),
            &snap_object,
        )
        .unwrap()
        .messages;
    let b = &m[0]["body"]["breakpoints"];
    assert_eq!(b[0]["verified"], true, "{b}");
    assert_eq!(b[1]["verified"], true, "{b}");
    assert_eq!(b[1]["line"], 13);
}

#[test]
fn snappoint_event_lines_are_file_lines_of_the_second_object() {
    let s = two_objects_session();
    let seq = AtomicU64::new(1);
    let e = s.snappoints_event(&seq);
    let mut lines: Vec<(String, i64)> = e["body"]["breakpoints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            (
                b["source"]["name"].as_str().unwrap().to_string(),
                b["line"].as_i64().unwrap(),
            )
        })
        .collect();
    lines.sort();
    // 0-based file rows: `x := 1` is row 4, `y := 2` is row 12.
    assert_eq!(
        lines,
        vec![
            ("CodeUnit%74610".to_string(), 4),
            ("CodeUnit%74611".to_string(), 12)
        ]
    );
}

#[test]
fn an_unchanged_file_with_two_objects_prints_no_warning() {
    let same = choose_two_objects(TWO_OBJECTS);
    assert!(
        same.notices.iter().all(|n| !n.contains("differs")),
        "{:?}",
        same.notices
    );
    // A line added inside Second moves its lines: that warns for Second only.
    let edited = TWO_OBJECTS.replace("        y := 2;\n", "        y := 2;\n        z := 3;\n");
    let changed =
        choose_two_objects(&edited.replace("    begin\n        y", "\n    begin\n        y"));
    let warnings: Vec<_> = changed
        .notices
        .iter()
        .filter(|n| n.contains("differs"))
        .collect();
    assert_eq!(warnings.len(), 1, "{:?}", changed.notices);
    assert!(warnings[0].contains("CodeUnit 74611"), "{warnings:?}");
}

/// A namespace and a using header, then two codeunits. Row 2 starts the
/// first object's leading trivia and row 10 starts the second's.
const HEADER_FILE: &str = concat!(
    "namespace Demo.Header;\n",
    "using System.Utilities;\n",
    "\n",
    "codeunit 74620 HFirst\n",
    "{\n",
    "    procedure A()\n",
    "    begin\n",
    "        x := 1;\n",
    "    end;\n",
    "}\n",
    "\n",
    "codeunit 74621 HSecond\n",
    "{\n",
    "    procedure B()\n",
    "    begin\n",
    "        y := 2;\n",
    "    end;\n",
    "}\n",
);
/// First and last zero-based row of each object of [`HEADER_FILE`].
const HEADER_OBJECTS: &[(usize, usize)] = &[(3, 9), (11, 17)];
const HEADER_WS_FILE: &str = "/ws/Header.al";

/// The rows of [`HEADER_FILE`] as the zip ships them, with CRLF line ends.
fn header_zip(rows: impl IntoIterator<Item = usize>) -> String {
    let lines: Vec<&str> = HEADER_FILE.lines().collect();
    rows.into_iter()
        .map(|r| format!("{}\r\n", lines[r]))
        .collect()
}

/// First runs `x := 1` at file row 7, which is unit row 7 because HFirst's
/// unit is the whole file. Second runs `y := 2`, unit row 7 of its own unit.
fn header_archive() -> SnapshotArchive {
    let mut first = ctx(0, "A", &[], &[7], &[7]);
    first.id = codeunit(74620);
    first.frames[0].id = first.id;
    let mut second = ctx(1, "B", &[], &[7], &[7]);
    second.id = codeunit(74621);
    second.frames[0].id = second.id;
    second.execution_span.start_time = 2000;
    let mut sources = HashMap::new();
    sources.insert((ObjectType::CodeUnit, 74620), header_zip(0..10));
    sources.insert(
        (ObjectType::CodeUnit, 74621),
        header_zip((0..2).chain(10..18)),
    );
    SnapshotArchive::from_parts(
        FormatVersion {
            major: 3,
            minor: 0,
            build: 0,
            revision: 0,
        },
        vec![first, second],
        sources,
    )
}

fn header_source(_t: i32, n: i32) -> Option<ResolvedSource> {
    let index = match n {
        74620 => 0,
        74621 => 1,
        _ => return None,
    };
    Some(ResolvedSource {
        path: PathBuf::from(HEADER_WS_FILE),
        line_shift: object_line_shift(HEADER_FILE, HEADER_OBJECTS, index),
        header_rows: object_header_rows(HEADER_FILE, HEADER_OBJECTS, index),
    })
}

fn choose_header_file() -> frame_sources::FrameSources {
    frame_sources::choose(
        &header_archive(),
        &HashMap::new(),
        &header_source,
        &|_, _| None,
        &|_| Some(HEADER_FILE.to_string()),
    )
}

#[test]
fn an_unchanged_file_with_header_rows_prints_no_warning() {
    let chosen = choose_header_file();
    assert!(
        chosen.notices.iter().all(|n| !n.contains("differs")),
        "{:?}",
        chosen.notices
    );
    assert_eq!(object_header_rows(HEADER_FILE, HEADER_OBJECTS, 1), 2);
}

#[test]
fn a_stop_in_the_second_object_after_header_rows_shows_its_file_line() {
    // Unit row 7 of HSecond is file row 15 plus the shift of that object.
    assert_eq!(15 + object_line_shift(HEADER_FILE, HEADER_OBJECTS, 1), 7);
    let chosen = choose_header_file();
    let mut s = ReplaySession::new(header_archive(), chosen.files, PathBuf::from("/cache"))
        .with_line_shifts(chosen.shifts);
    let seq = AtomicU64::new(1);
    let mut lines = Vec::new();
    for command in ["configurationDone", "continue"] {
        s.handle(&seq, 1, command, &json!({}), &no_resolve).unwrap();
        let st = s
            .handle(&seq, 2, "stackTrace", &json!({}), &no_resolve)
            .unwrap()
            .messages;
        let frame = &st[0]["body"]["stackFrames"][0];
        assert_eq!(frame["source"]["path"], HEADER_WS_FILE);
        lines.push((frame["line"].clone(), frame["endLine"].clone()));
    }
    // 1-based file lines: `x := 1` is line 8, `y := 2` is line 16.
    assert_eq!(lines, vec![(json!(8), json!(8)), (json!(16), json!(16))]);
}

fn queued_snap_lines() -> crate::dap::native_dap::PendingBreakpoints {
    let mut pending = HashMap::new();
    pending.insert(
        SNAP_FILE.to_string(),
        crate::dap::native_dap::PendingSource {
            requests: vec![(5, String::new()), (13, String::new())],
            ids: vec![901, 902],
        },
    );
    pending
}

/// A replay launch with a queued breakpoint writes the response, the
/// snappoints event, the breakpoint events with the queued ids, then the
/// notices, and the sequence numbers rise in that order.
#[test]
fn a_replay_launch_writes_its_messages_in_sequence_order() {
    let mut s = two_objects_session();
    let seq = AtomicU64::new(1);
    let messages = launch_messages(
        &mut s,
        queued_snap_lines(),
        &snap_object,
        &seq,
        (4, "launch"),
        &["a notice".to_string()],
    );
    let kinds: Vec<String> = messages
        .iter()
        .map(|m| {
            m["event"]
                .as_str()
                .or(m["command"].as_str())
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "launch",
            "al/updateSnappointsEvent",
            "breakpoint",
            "breakpoint",
            "output"
        ]
    );
    let seqs: Vec<i64> = messages
        .iter()
        .map(|m| m["seq"].as_i64().unwrap())
        .collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
    let rows: Vec<(i64, bool, i64)> = messages[2..4]
        .iter()
        .map(|e| {
            assert_eq!(e["body"]["reason"], "changed");
            let row = &e["body"]["breakpoint"];
            (
                row["id"].as_i64().unwrap(),
                row["verified"].as_bool().unwrap(),
                row["line"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(rows, [(901, true, 5), (902, true, 13)]);
}

/// After the launch, a `setBreakpoints` that sends a queued line again
/// answers it with the queued id. A line taken out loses its id.
#[test]
fn queued_ids_are_kept_by_later_requests() {
    let mut s = two_objects_session();
    let seq = AtomicU64::new(1);
    launch_messages(
        &mut s,
        queued_snap_lines(),
        &snap_object,
        &seq,
        (4, "launch"),
        &[],
    );
    let mut ids = |lines: &[i64]| -> Vec<i64> {
        let request = json!({
            "source": {"path": SNAP_FILE},
            "breakpoints": lines.iter().map(|l| json!({"line": l})).collect::<Vec<_>>(),
        });
        let reply = s
            .handle(&seq, 9, "setBreakpoints", &request, &snap_object)
            .unwrap();
        reply.messages[0]["body"]["breakpoints"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_i64().unwrap())
            .collect()
    };
    assert_eq!(ids(&[5, 13]), [901, 902]);
    assert_eq!(ids(&[13, 5]), [902, 901]);
    assert_eq!(ids(&[5]), [901]);
    let again = ids(&[5, 13]);
    assert_eq!(again[0], 901);
    assert!(again[1] != 902 && again[1] != 0, "{again:?}");
}

/// A named pipe with no writer as the snapshot file fails the launch instead
/// of waiting for a writer.
#[cfg(unix)]
#[tokio::test]
async fn a_named_pipe_as_the_snapshot_fails_the_launch() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("pipe.zip");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(made.success());
    let st = test_state();
    let launch = run_request_on(
        &st,
        "launch",
        json!({"snapshotFileName": fifo.display().to_string()}),
    );
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), launch).await;
    let Ok((_, frames)) = outcome else {
        // Let the blocked read finish so the runtime can shut down.
        let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
        panic!("the launch waited 30 seconds on a named pipe with no writer");
    };
    assert_eq!(frames[0]["success"], false);
    let message = frames[0]["message"].as_str().unwrap();
    assert!(message.contains("not a regular file"), "{message}");
}

/// A snapshot file over the size cap fails the launch before it is read.
#[cfg(unix)]
#[tokio::test]
async fn a_snapshot_over_the_size_cap_fails_before_it_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let big = dir.path().join("big.zip");
    // Sparse: no data blocks are written.
    std::fs::File::create(&big)
        .unwrap()
        .set_len(al_bc::bc_client::MAX_BC_BINARY_RESPONSE_BYTES + 1)
        .unwrap();
    let st = test_state();
    let (_, frames) = run_request_on(
        &st,
        "launch",
        json!({"snapshotFileName": big.display().to_string()}),
    )
    .await;
    assert_eq!(frames[0]["success"], false);
    let message = frames[0]["message"].as_str().unwrap();
    assert!(message.contains("larger than"), "{message}");
}
