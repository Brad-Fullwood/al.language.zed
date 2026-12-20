//! Property test: the CodeLens reference counts of one long-lived workspace
//! equal the counts of a fresh workspace built from the current file texts.
//!
//! The reference counter keeps state between requests: the identifier
//! prefilter decides which caller files are walked, cached per-file
//! declarations and sites are keyed by declaration signature, namespace,
//! arities, matcher pattern and skipped parse, and the whole result is cached
//! per workspace generation. The operations below change the target overloads
//! (parameter lists, including a type change at the same count, and the
//! `local` modifier, which decides the binding of a call from another object
//! when two overloads take the same count) and the caller files (bodies, add,
//! remove, rename, syntax break and repair),
//! and the counts are compared after every operation, twice, so a warm cache
//! is also read.
//!
//! Case count follows `PROPTEST_CASES` (default 32).

use al_analysis::queries::code_lens::{code_lens, CodeLensKind};
use al_workspace::Workspace;
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use url::Url;

fn config() -> ProptestConfig {
    ProptestConfig {
        cases: std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(32),
        ..ProptestConfig::default()
    }
}

const TARGET_ID: u32 = 50100;
const CALLER_BASE: u32 = 50101;
const CALLER_IDS: std::ops::Range<u32> = 50101..50106;
const SLOTS: usize = 5;
const NAMES: [&str; 4] = ["Run", "RUN", "Post", "\"Calc Total\""];
const PARAMS: [&str; 4] = ["", "X: Integer", "X: Integer; Y: Text", "X: Text"];
const CALLS: [&str; 8] = [
    "T.Run();",
    "T.Run(1);",
    "T.RUN(1, 'a');",
    "T.\"Calc Total\"();",
    "T.Post;",
    "T.Post();",
    "Message('x');",
    "Run();",
];

fn target_uri() -> Url {
    Url::from_file_path(PathBuf::from("/ws/src/Target.al")).unwrap()
}

fn caller_path(slot: usize) -> PathBuf {
    PathBuf::from(format!("/ws/src/Caller{slot}.al"))
}

/// Open the target document and index it, as the workspace does on an edit.
fn open_and_index(ws: &Workspace, uri: &Url, text: &str) {
    ws.documents
        .replace_or_open(uri.clone(), text.to_string())
        .unwrap();
    al_workspace::on_document_change(ws, uri, text);
}

/// Sorted (declaration line, count) pairs of the reference lenses.
fn counts(ws: &Workspace, doc: &Url) -> Result<Vec<(u32, usize)>, TestCaseError> {
    let mut out: Vec<(u32, usize)> = code_lens(ws, doc)
        .map_err(TestCaseError::fail)?
        .into_iter()
        .filter_map(|lens| match lens.kind {
            CodeLensKind::Reference(n) => Some((lens.range.start.line, n)),
            _ => None,
        })
        .collect();
    out.sort();
    Ok(out)
}

#[derive(Debug, Clone, PartialEq)]
struct Caller {
    id: u32,
    calls: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq)]
struct State {
    /// Target overloads as (name index, parameter index, local).
    overloads: Vec<(usize, usize, bool)>,
    /// Caller files by path slot. Each caller keeps its object id on rename.
    callers: BTreeMap<usize, Caller>,
    /// Path slots whose caller has an unclosed block comment.
    broken: BTreeSet<usize>,
}

impl State {
    fn target_text(&self) -> String {
        let procs: String = self
            .overloads
            .iter()
            .map(|&(name, params, local)| {
                format!(
                    "    {}procedure {}({})\n    begin\n    end;\n",
                    if local { "local " } else { "" },
                    NAMES[name],
                    PARAMS[params]
                )
            })
            .collect();
        format!("codeunit {TARGET_ID} \"Target\"\n{{\n{procs}}}\n")
    }

    fn caller_texts(&self) -> BTreeMap<usize, String> {
        self.callers
            .iter()
            .map(|(slot, caller)| (*slot, caller_text(caller, self.broken.contains(slot))))
            .collect()
    }
}

fn caller_text(caller: &Caller, broken: bool) -> String {
    let calls: String = caller
        .calls
        .iter()
        .map(|&call| format!("        {}\n", CALLS[call]))
        .collect();
    let marker = if broken { "    {\n" } else { "" };
    format!(
        "codeunit {id} Caller{id}\n{{\n    procedure Invoke()\n    var\n        T: Codeunit Target;\n    begin\n{calls}    end;\n\n    procedure Run()\n    begin\n    end;\n{marker}}}\n",
        id = caller.id
    )
}

#[derive(Debug, Clone)]
enum Op {
    /// Add a caller file, or change the calls of the one in the slot.
    PutCaller(usize, u32, Vec<usize>),
    RemoveCaller(usize),
    RenameCaller(usize, usize),
    /// Leave an unclosed block comment in the caller.
    BreakCaller(usize),
    RepairCaller(usize),
    /// Change the parameter list of one target overload.
    SetParams(usize, usize),
    AddOverload(usize, usize),
    RemoveOverload(usize),
    /// Add or remove the `local` modifier of one target overload.
    ToggleLocal(usize),
}

impl State {
    fn apply(&mut self, op: &Op) {
        match *op {
            Op::PutCaller(slot, id, ref calls) => {
                let slot = slot % SLOTS;
                let id = self.callers.get(&slot).map_or(id, |caller| caller.id);
                if self.callers.iter().any(|(s, c)| *s != slot && c.id == id) {
                    return;
                }
                self.callers.insert(
                    slot,
                    Caller {
                        id,
                        calls: calls.clone(),
                    },
                );
            }
            Op::RemoveCaller(slot) => {
                let slot = slot % SLOTS;
                self.callers.remove(&slot);
                self.broken.remove(&slot);
            }
            Op::RenameCaller(from, to) => {
                let (from, to) = (from % SLOTS, to % SLOTS);
                if from == to || self.callers.contains_key(&to) {
                    return;
                }
                let Some(caller) = self.callers.remove(&from) else {
                    return;
                };
                self.callers.insert(to, caller);
                if self.broken.remove(&from) {
                    self.broken.insert(to);
                }
            }
            Op::BreakCaller(slot) => {
                let slot = slot % SLOTS;
                if self.callers.contains_key(&slot) {
                    self.broken.insert(slot);
                }
            }
            Op::RepairCaller(slot) => {
                self.broken.remove(&(slot % SLOTS));
            }
            Op::SetParams(index, params) => {
                let len = self.overloads.len();
                self.overloads[index % len].1 = params % PARAMS.len();
            }
            Op::AddOverload(name, params) => {
                if self.overloads.len() < 4 {
                    self.overloads
                        .push((name % NAMES.len(), params % PARAMS.len(), false));
                }
            }
            Op::ToggleLocal(index) => {
                let len = self.overloads.len();
                let overload = &mut self.overloads[index % len];
                overload.2 = !overload.2;
            }
            Op::RemoveOverload(index) => {
                let len = self.overloads.len();
                if len > 2 {
                    self.overloads.remove(index % len);
                }
            }
        }
    }
}

/// The files a long-lived workspace currently holds, to diff the next state against.
#[derive(Default)]
struct Synced {
    target: String,
    callers: BTreeMap<usize, String>,
}

/// Bring the long-lived workspace from the synced files to the state's files.
fn sync(ws: &Workspace, synced: &mut Synced, state: &State) {
    let target = state.target_text();
    let callers = state.caller_texts();
    for slot in synced.callers.keys() {
        if !callers.contains_key(slot) {
            ws.file_index.remove_file(&caller_path(*slot));
            ws.mark_generation_changed();
        }
    }
    for (slot, text) in &callers {
        if synced.callers.get(slot) != Some(text) {
            ws.file_index.add_file(caller_path(*slot), text.clone());
            ws.mark_generation_changed();
        }
    }
    if synced.target != target {
        open_and_index(ws, &target_uri(), &target);
    }
    *synced = Synced { target, callers };
}

fn build_fresh(state: &State) -> Workspace {
    let ws = Workspace::new();
    open_and_index(&ws, &target_uri(), &state.target_text());
    for (slot, text) in state.caller_texts() {
        ws.file_index.add_file(caller_path(slot), text);
        ws.mark_generation_changed();
    }
    ws
}

fn check(ws: &Workspace, state: &State, step: &str) -> Result<(), TestCaseError> {
    let uri = target_uri();
    let expected = counts(&build_fresh(state), &uri)?;
    let first = counts(ws, &uri)?;
    let second = counts(ws, &uri)?;
    prop_assert_eq!(
        &first,
        &expected,
        "after {}: first request differs from the fresh build",
        step
    );
    prop_assert_eq!(
        &second,
        &expected,
        "after {}: warm request differs from the fresh build",
        step
    );
    Ok(())
}

fn arb_caller_calls() -> impl Strategy<Value = Vec<usize>> {
    prop::collection::vec(0..CALLS.len(), 0..5)
}

fn arb_state() -> impl Strategy<Value = State> {
    (
        prop::collection::vec((0..NAMES.len(), 0..PARAMS.len(), any::<bool>()), 2..=4),
        prop::collection::btree_map(0..SLOTS, arb_caller_calls(), 1..=4),
    )
        .prop_map(|(overloads, callers)| State {
            overloads,
            callers: callers
                .into_iter()
                .map(|(slot, calls)| {
                    (
                        slot,
                        Caller {
                            id: CALLER_BASE + slot as u32,
                            calls,
                        },
                    )
                })
                .collect(),
            broken: BTreeSet::new(),
        })
}

fn arb_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0..SLOTS, prop::sample::select(CALLER_IDS.collect::<Vec<u32>>()), arb_caller_calls())
            .prop_map(|(slot, id, calls)| Op::PutCaller(slot, id, calls)),
        1 => (0..SLOTS).prop_map(Op::RemoveCaller),
        2 => (0..SLOTS, 0..SLOTS).prop_map(|(from, to)| Op::RenameCaller(from, to)),
        1 => (0..SLOTS).prop_map(Op::BreakCaller),
        1 => (0..SLOTS).prop_map(Op::RepairCaller),
        2 => (0..4usize, 0..PARAMS.len()).prop_map(|(index, params)| Op::SetParams(index, params)),
        1 => (0..NAMES.len(), 0..PARAMS.len()).prop_map(|(name, params)| Op::AddOverload(name, params)),
        1 => (0..4usize).prop_map(Op::RemoveOverload),
        2 => (0..4usize).prop_map(Op::ToggleLocal),
    ]
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn code_lens_counts_match_a_fresh_build(
        init in arb_state(),
        ops in prop::collection::vec(arb_op(), 1..20),
    ) {
        let mut state = init;
        let ws = Workspace::new();
        let mut synced = Synced::default();
        sync(&ws, &mut synced, &state);
        check(&ws, &state, "the initial files")?;
        for op in &ops {
            state.apply(op);
            sync(&ws, &mut synced, &state);
            check(&ws, &state, &format!("{op:?}"))?;
        }
    }
}

/// Exact counts for the prefilter that both workspaces share: a caller file
/// that names Post twice counts 2, and Run, which it does not call, counts 0.
#[test]
fn fixture_code_lens_counts_the_caller() {
    let ws = Workspace::new();
    let state = State {
        overloads: vec![(0, 0, false), (2, 0, false)],
        callers: BTreeMap::from([(
            0,
            Caller {
                id: CALLER_BASE,
                calls: vec![4, 5],
            },
        )]),
        broken: BTreeSet::new(),
    };
    let mut synced = Synced::default();
    sync(&ws, &mut synced, &state);
    assert_eq!(counts(&ws, &target_uri()).unwrap(), vec![(2, 0), (5, 2)]);
}

/// Two one-parameter overloads, one local: the call from Caller binds to the
/// visible one. Removing `local` or changing only a parameter type keeps the
/// names and parameter counts of the target, so only the signature of its
/// objects tells the per-file cache that the bindings changed.
#[test]
fn same_count_edits_of_the_target_refresh_the_counts() {
    let ws = Workspace::new();
    let mut state = State {
        overloads: vec![(0, 1, false), (0, 3, true)],
        callers: BTreeMap::from([(
            0,
            Caller {
                id: CALLER_BASE,
                calls: vec![1],
            },
        )]),
        broken: BTreeSet::new(),
    };
    let mut synced = Synced::default();
    sync(&ws, &mut synced, &state);
    assert_eq!(counts(&ws, &target_uri()).unwrap(), vec![(2, 1), (5, 0)]);
    let steps = [
        (Op::ToggleLocal(1), vec![]),
        (Op::ToggleLocal(0), vec![(2, 0), (5, 1)]),
        (Op::SetParams(1, 1), vec![(2, 0), (5, 1)]),
        (Op::ToggleLocal(1), vec![(2, 0), (5, 0)]),
    ];
    for (op, expected) in steps {
        state.apply(&op);
        sync(&ws, &mut synced, &state);
        assert_eq!(counts(&ws, &target_uri()).unwrap(), expected, "{op:?}");
        check(&ws, &state, &format!("{op:?}")).unwrap();
    }
}
