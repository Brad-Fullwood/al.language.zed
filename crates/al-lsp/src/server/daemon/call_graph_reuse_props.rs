//! Property test: a long-lived workspace that keeps its call graph build
//! across disk edits classifies tests the same way as a workspace opened
//! fresh on the same directory.
//!
//! The universe is one test codeunit (50100 Checks) with one or two `[Test]`
//! procedures, and up to four other codeunits (50101 to 50104) whose
//! procedures are empty, commit, message, or call a procedure of another
//! codeunit through a `Codeunit` variable. The operations rewrite bodies,
//! add comments, add, remove and re-type procedures, add and delete codeunit
//! files, and break and repair the syntax. The files are written to disk and
//! the whole `tests.classify` result of the warm workspace must equal the
//! result of a cold workspace after each operation.
//!
//! Case count follows `PROPTEST_CASES` (default 8). Every case opens its
//! workspaces from disk, so the default stays small.

use super::*;
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

const UNIT_SLOTS: usize = 4;
const NAMES: [&str; 3] = ["Run", "Post", "Calc"];
const PARAMS: [&str; 3] = ["", "X: Integer", "X: Integer; Y: Text"];
const TEST_NAMES: [&str; 2] = ["Sample", "Second"];
const APP_JSON: &str = r#"{"id":"00000000-0000-0000-0000-000000000001","name":"A","publisher":"P",
    "version":"1.0.0.0","idRanges":[{"from":50100,"to":50199}]}"#;

fn config() -> ProptestConfig {
    ProptestConfig {
        cases: std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(8),
        ..ProptestConfig::default()
    }
}

#[derive(Clone, Debug)]
enum Body {
    Empty,
    Commit,
    Message,
    /// Calls the procedure `NAMES[name]` on the codeunit in `slot`.
    Call {
        slot: usize,
        name: usize,
    },
}

#[derive(Clone, Debug)]
struct Proc {
    name: usize,
    params: usize,
    body: Body,
}

#[derive(Clone, Debug, Default)]
struct Unit {
    procs: Vec<Proc>,
    /// Leaves a `begin` without its `end;` at the end of the codeunit.
    broken: bool,
    /// Adds a comment line when above zero. The count changes the text only.
    comments: u32,
}

#[derive(Clone, Debug)]
struct Project {
    tests: Vec<Body>,
    units: [Option<Unit>; UNIT_SLOTS],
}

#[derive(Clone, Debug)]
enum Op {
    SetTestBody {
        test: usize,
        body: Body,
    },
    SetBody {
        slot: usize,
        proc: usize,
        body: Body,
    },
    Comment {
        slot: usize,
    },
    AddProc {
        slot: usize,
        name: usize,
        params: usize,
    },
    RemoveProc {
        slot: usize,
        proc: usize,
    },
    ChangeParams {
        slot: usize,
        proc: usize,
        params: usize,
    },
    AddUnit {
        slot: usize,
    },
    DeleteUnit {
        slot: usize,
    },
    Break {
        slot: usize,
    },
    Repair {
        slot: usize,
    },
}

fn callee(slot: usize) -> String {
    format!("Other{}", slot + 1)
}

fn procedure_text(name: &str, params: &str, body: &Body) -> String {
    let (var, statement) = match body {
        Body::Empty => (String::new(), String::new()),
        Body::Commit => (String::new(), "        Commit();\n".to_string()),
        Body::Message => (String::new(), "        Message('x');\n".to_string()),
        Body::Call { slot, name } => (
            format!("    var\n        Callee: Codeunit {};\n", callee(*slot)),
            format!("        Callee.{}();\n", NAMES[name % NAMES.len()]),
        ),
    };
    format!("    procedure {name}({params})\n{var}    begin\n{statement}    end;\n")
}

fn checks_text(tests: &[Body]) -> String {
    let mut text = String::from("codeunit 50100 Checks\n{\n    Subtype = Test;\n\n");
    for (index, body) in tests.iter().enumerate() {
        text.push_str("    [Test]\n");
        text.push_str(&procedure_text(TEST_NAMES[index], "", body));
        text.push('\n');
    }
    text.push_str("}\n");
    text
}

fn unit_text(slot: usize, unit: &Unit) -> String {
    let mut text = format!("codeunit {} {}\n{{\n", 50101 + slot, callee(slot));
    if unit.comments > 0 {
        text.push_str(&format!("    // note {}\n", unit.comments));
    }
    for proc in &unit.procs {
        text.push_str(&procedure_text(
            NAMES[proc.name % NAMES.len()],
            PARAMS[proc.params % PARAMS.len()],
            &proc.body,
        ));
    }
    if unit.broken {
        text.push_str("    procedure Broken()\n    begin\n");
    }
    text.push_str("}\n");
    text
}

impl Project {
    fn unit_mut(&mut self, slot: usize) -> Option<&mut Unit> {
        self.units[slot % UNIT_SLOTS].as_mut()
    }

    fn proc_mut(&mut self, slot: usize, proc: usize) -> Option<&mut Proc> {
        let unit = self.unit_mut(slot)?;
        let len = unit.procs.len();
        if len == 0 {
            return None;
        }
        unit.procs.get_mut(proc % len)
    }

    fn apply(&mut self, op: &Op) {
        match op {
            Op::SetTestBody { test, body } => {
                let index = test % self.tests.len();
                self.tests[index] = body.clone();
            }
            Op::SetBody { slot, proc, body } => {
                if let Some(proc) = self.proc_mut(*slot, *proc) {
                    proc.body = body.clone();
                }
            }
            Op::Comment { slot } => {
                if let Some(unit) = self.unit_mut(*slot) {
                    unit.comments += 1;
                }
            }
            Op::AddProc { slot, name, params } => {
                let (name, params) = (name % NAMES.len(), params % PARAMS.len());
                let Some(unit) = self.unit_mut(*slot) else {
                    return;
                };
                // A second procedure with the same name and parameters is a
                // compile error, so the op does nothing in that case.
                let clash = unit
                    .procs
                    .iter()
                    .any(|proc| proc.name == name && proc.params == params);
                if !clash {
                    unit.procs.push(Proc {
                        name,
                        params,
                        body: Body::Empty,
                    });
                }
            }
            Op::RemoveProc { slot, proc } => {
                let Some(unit) = self.unit_mut(*slot) else {
                    return;
                };
                if !unit.procs.is_empty() {
                    let index = proc % unit.procs.len();
                    unit.procs.remove(index);
                }
            }
            Op::ChangeParams { slot, proc, params } => {
                let params = params % PARAMS.len();
                let Some(unit) = self.unit_mut(*slot) else {
                    return;
                };
                if unit.procs.is_empty() {
                    return;
                }
                let index = proc % unit.procs.len();
                let name = unit.procs[index].name;
                let clash = unit.procs.iter().enumerate().any(|(other, proc)| {
                    other != index && proc.name == name && proc.params == params
                });
                if !clash {
                    unit.procs[index].params = params;
                }
            }
            Op::AddUnit { slot } => {
                let entry = &mut self.units[slot % UNIT_SLOTS];
                if entry.is_none() {
                    *entry = Some(Unit::default());
                }
            }
            Op::DeleteUnit { slot } => {
                self.units[slot % UNIT_SLOTS] = None;
            }
            Op::Break { slot } => {
                if let Some(unit) = self.unit_mut(*slot) {
                    unit.broken = true;
                }
            }
            Op::Repair { slot } => {
                if let Some(unit) = self.unit_mut(*slot) {
                    unit.broken = false;
                }
            }
        }
    }
}

/// Whether the warm workspace should reuse its kept call graph build after
/// `op`. `None` where the op adds or removes a local variable section or
/// breaks a procedure, which this test does not pin down.
fn reuse_expected(project: &Project, op: &Op) -> Option<bool> {
    let plain = |body: &Body| !matches!(body, Body::Call { .. });
    match op {
        Op::Comment { .. } => Some(true),
        Op::SetTestBody { test, body } => {
            let old = &project.tests[test % project.tests.len()];
            (plain(old) && plain(body)).then_some(true)
        }
        Op::SetBody { slot, proc, body } => {
            let mut copy = project.clone();
            let old = copy.proc_mut(*slot, *proc)?.body.clone();
            (plain(&old) && plain(body)).then_some(true)
        }
        Op::AddProc { .. }
        | Op::RemoveProc { .. }
        | Op::ChangeParams { .. }
        | Op::AddUnit { .. }
        | Op::DeleteUnit { .. } => Some(false),
        Op::Break { .. } | Op::Repair { .. } => None,
    }
}

/// Writes the files that differ from `written`, which holds the text last
/// written for each file name. True when a file was written or removed.
fn sync(root: &Path, project: &Project, written: &mut BTreeMap<String, String>) -> bool {
    let mut changed = false;
    let mut desired = BTreeMap::new();
    desired.insert("Checks.al".to_string(), checks_text(&project.tests));
    for (slot, unit) in project.units.iter().enumerate() {
        if let Some(unit) = unit {
            desired.insert(format!("Other{}.al", slot + 1), unit_text(slot, unit));
        }
    }
    let stale: Vec<String> = written
        .keys()
        .filter(|name| !desired.contains_key(*name))
        .cloned()
        .collect();
    for name in stale {
        std::fs::remove_file(root.join(&name)).expect("remove codeunit file");
        written.remove(&name);
        changed = true;
    }
    for (name, text) in desired {
        if written.get(&name) != Some(&text) {
            std::fs::write(root.join(&name), &text).expect("write codeunit file");
            written.insert(name, text);
            changed = true;
        }
    }
    changed
}

async fn open(root: &Path) -> Arc<Workspace> {
    let ws = Arc::new(Workspace::new());
    initialize_daemon_workspace(&ws, root).await.unwrap();
    ws
}

async fn classify(ws: &Arc<Workspace>) -> serde_json::Value {
    dispatch_request(ws, Request::new(1, "tests.classify", None), &Notify::new())
        .await
        .result
        .expect("test classification")
}

async fn assert_matches_cold(
    warm: &Arc<Workspace>,
    root: &Path,
    step: &str,
) -> Result<(), TestCaseError> {
    let warm_result = classify(warm).await;
    let cold_result = classify(&open(root).await).await;
    prop_assert_eq!(
        warm_result,
        cold_result,
        "warm and cold tests.classify differ after {}",
        step
    );
    Ok(())
}

async fn run_case(mut project: Project, ops: Vec<Op>) -> Result<(), TestCaseError> {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    std::fs::write(root.join("app.json"), APP_JSON).expect("app.json");
    let mut written = BTreeMap::new();
    sync(root, &project, &mut written);
    let warm = open(root).await;
    assert_matches_cold(&warm, root, "the initial files").await?;
    for op in &ops {
        let expected = reuse_expected(&project, op);
        let before = warm.call_graph_reuse_counts().0;
        project.apply(op);
        let changed = sync(root, &project, &mut written);
        assert_matches_cold(&warm, root, &format!("{op:?}")).await?;
        if let (true, Some(expected)) = (changed, expected) {
            prop_assert_eq!(
                warm.call_graph_reuse_counts().0 - before,
                u64::from(expected),
                "call graph reuse after {:?}",
                op
            );
        }
    }
    Ok(())
}

fn arb_body() -> impl Strategy<Value = Body> {
    prop_oneof![
        Just(Body::Empty),
        Just(Body::Commit),
        Just(Body::Message),
        (0..UNIT_SLOTS, 0..NAMES.len()).prop_map(|(slot, name)| Body::Call { slot, name }),
    ]
}

fn arb_project() -> impl Strategy<Value = Project> {
    (
        prop::collection::vec(arb_body(), 1..=2),
        1..=3usize,
        prop::collection::vec(
            prop::collection::vec((0..NAMES.len(), 0..PARAMS.len(), arb_body()), 0..=3),
            UNIT_SLOTS,
        ),
    )
        .prop_map(|(tests, present, procs)| {
            let units = std::array::from_fn(|slot| {
                (slot < present).then(|| {
                    let mut unit = Unit::default();
                    for (name, params, body) in procs[slot].clone() {
                        let clash = unit
                            .procs
                            .iter()
                            .any(|proc| proc.name == name && proc.params == params);
                        if !clash {
                            unit.procs.push(Proc { name, params, body });
                        }
                    }
                    unit
                })
            });
            Project { tests, units }
        })
}

fn arb_op() -> impl Strategy<Value = Op> {
    let slot = 0..UNIT_SLOTS;
    let proc = 0..4usize;
    let name = 0..NAMES.len();
    let params = 0..PARAMS.len();
    prop_oneof![
        (0..2usize, arb_body()).prop_map(|(test, body)| Op::SetTestBody { test, body }),
        (slot.clone(), proc.clone(), arb_body()).prop_map(|(slot, proc, body)| Op::SetBody {
            slot,
            proc,
            body
        }),
        slot.clone().prop_map(|slot| Op::Comment { slot }),
        (slot.clone(), name, params.clone()).prop_map(|(slot, name, params)| Op::AddProc {
            slot,
            name,
            params
        }),
        (slot.clone(), proc.clone()).prop_map(|(slot, proc)| Op::RemoveProc { slot, proc }),
        (slot.clone(), proc, params).prop_map(|(slot, proc, params)| Op::ChangeParams {
            slot,
            proc,
            params
        }),
        slot.clone().prop_map(|slot| Op::AddUnit { slot }),
        slot.clone().prop_map(|slot| Op::DeleteUnit { slot }),
        slot.clone().prop_map(|slot| Op::Break { slot }),
        slot.prop_map(|slot| Op::Repair { slot }),
    ]
}

proptest! {
    #![proptest_config(config())]

    /// The warm workspace classifies every test the same as a cold one after
    /// each disk edit of a random sequence of up to six operations.
    #[test]
    fn warm_classification_matches_cold_after_each_op(
        (project, ops) in (arb_project(), prop::collection::vec(arb_op(), 0..=6)),
    ) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        runtime.block_on(run_case(project, ops))?;
    }
}
