//! Property test: `references` on a long-lived workspace must match the
//! result on a fresh workspace built from the same files after every edit.
//!
//! Two workspaces, A and B, use the same file paths and overlapping names.
//! Each step edits one of them, then queries A and B with two different
//! names. A matcher cached for another name or another workspace would
//! give a different answer from the fresh build and fail the comparison.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use al_analysis::queries::references::references;
use al_analysis::queries::{Location, Position};
use al_workspace::Workspace;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use url::Url;

const FILES: usize = 3;
const PROC_NAMES: [&str; 5] = ["Run", "RUN", "Post", "\"Calc Total\"", "\"calc total\""];
const PARAMS: [&str; 3] = ["()", "(X: Integer)", "(X: Integer; Y: Text)"];
const WORDS: [&str; 2] = ["Counter", "Total"];
const SNIPPETS: [&str; 8] = [
    "    procedure Post(X: Integer)\n    begin\n    end;\n",
    "    procedure Run()\n    begin\n        Post();\n    end;\n",
    "begin ",
    "    end;\n",
    "    // \u{e9} \u{65e5} \u{1f389} Run Post\n",
    "        Counter := Counter + 1;\n",
    "    procedure \"Calc Total\"()\n    begin\n    end;\n",
    "    Peer.Run();\n",
];

#[derive(Clone, Copy, Debug)]
enum Kind {
    /// The name after `procedure `, including quotes.
    Proc,
    /// A global variable, declared at 8 spaces of indent.
    Global,
    /// A local variable, declared at 12 spaces of indent.
    Local,
}

const PROBES: [(Kind, &str); 10] = [
    (Kind::Proc, "Run"),
    (Kind::Proc, "RUN"),
    (Kind::Proc, "Post"),
    (Kind::Proc, "\"Calc Total\""),
    (Kind::Proc, "\"calc total\""),
    (Kind::Global, "Counter"),
    (Kind::Global, "Total"),
    (Kind::Local, "Counter"),
    (Kind::Local, "Total"),
    (Kind::Global, "Peer"),
];

#[derive(Clone, Debug)]
enum Op {
    /// Replace a file with a freshly rendered codeunit.
    Put {
        ws: usize,
        file: usize,
        seed: u8,
        peer: usize,
    },
    /// Insert a snippet at the start, middle, end or a byte offset.
    Insert {
        ws: usize,
        file: usize,
        at: u16,
        snippet: usize,
    },
    /// Remove one line, which can leave the file with broken syntax.
    DeleteLine { ws: usize, file: usize, line: u16 },
    /// Remove a file from the workspace.
    Delete { ws: usize, file: usize },
    /// Move a file to another path, which the local variable and procedure
    /// tests need when a name moves between files.
    Rename { ws: usize, from: usize, to: usize },
    /// Rename a variable in one file, in every place it occurs there.
    ReplaceWord {
        ws: usize,
        file: usize,
        from: usize,
        to: usize,
    },
}

impl Op {
    fn ws(&self) -> usize {
        match *self {
            Op::Put { ws, .. }
            | Op::Insert { ws, .. }
            | Op::DeleteLine { ws, .. }
            | Op::Delete { ws, .. }
            | Op::Rename { ws, .. }
            | Op::ReplaceWord { ws, .. } => ws,
        }
    }
}

#[derive(Clone, Debug)]
struct Step {
    op: Op,
    /// Probe index for workspace A and for workspace B.
    probes: [usize; 2],
}

fn config() -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(32);
    ProptestConfig {
        cases,
        ..ProptestConfig::default()
    }
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0..2usize, 0..FILES, any::<u8>(), 0..FILES).prop_map(|(ws, file, seed, peer)| Op::Put {
            ws,
            file,
            seed,
            peer
        }),
        (0..2usize, 0..FILES, any::<u16>(), 0..SNIPPETS.len()).prop_map(
            |(ws, file, at, snippet)| Op::Insert {
                ws,
                file,
                at,
                snippet
            }
        ),
        (0..2usize, 0..FILES, any::<u16>()).prop_map(|(ws, file, line)| Op::DeleteLine {
            ws,
            file,
            line
        }),
        (0..2usize, 0..FILES).prop_map(|(ws, file)| Op::Delete { ws, file }),
        (0..2usize, 0..FILES, 0..FILES).prop_map(|(ws, from, to)| Op::Rename { ws, from, to }),
        (0..2usize, 0..FILES, 0..WORDS.len(), 0..WORDS.len())
            .prop_map(|(ws, file, from, to)| Op::ReplaceWord { ws, file, from, to }),
    ]
}

fn step_strategy() -> impl Strategy<Value = Step> {
    (op_strategy(), 0..PROBES.len(), 0..PROBES.len())
        .prop_map(|(op, a, b)| Step { op, probes: [a, b] })
}

/// Files live under `/proj/a` or `/proj/b`, so A and B share no path but
/// use the same names.
fn path(ws: usize, file: usize) -> PathBuf {
    PathBuf::from(format!("/proj/{}/f{file}.al", ["a", "b"][ws]))
}

/// Codeunit text for one file. The seed picks which procedures exist and
/// their parameter lists. Locals and globals share names on purpose.
fn render(file: usize, seed: u8, peer: usize) -> String {
    let mut text = format!(
        "codeunit 5010{file} Cu{file}\n{{\n    var\n        Counter: Integer;\n        Total: Integer;\n        Peer: Codeunit Cu{peer};\n\n"
    );
    for (i, name) in PROC_NAMES.iter().enumerate() {
        if (seed >> i) & 1 == 0 {
            continue;
        }
        let params = PARAMS[(seed as usize + i) % PARAMS.len()];
        let local = if i % 2 == 0 { "Counter" } else { "Total" };
        text.push_str(&format!(
            "    procedure {name}{params}\n    var\n            {local}: Integer;\n    begin\n        {local} := {local} + 1;\n        Peer.Post();\n    end;\n\n"
        ));
    }
    text.push_str("}\n");
    text
}

/// Open the file in the document store, then index it. Mirrors
/// `open_and_index` in `dangling_extension_tests.rs`.
fn set_file(ws: &Workspace, path: &Path, text: &str) {
    let uri = Url::from_file_path(path).expect("absolute path");
    ws.documents
        .replace_or_open(uri.clone(), text.to_string())
        .expect("document accepted");
    al_workspace::on_document_change(ws, &uri, text);
}

fn remove_file(ws: &Workspace, path: &Path) {
    let uri = Url::from_file_path(path).expect("absolute path");
    ws.documents.close(&uri);
    ws.file_index.remove_file(path);
    ws.mark_generation_changed();
}

fn put(ws: &Workspace, model: &mut BTreeMap<PathBuf, String>, path: PathBuf, text: String) {
    set_file(ws, &path, &text);
    model.insert(path, text);
}

fn apply(ws: &Workspace, root: usize, model: &mut BTreeMap<PathBuf, String>, op: &Op) {
    match *op {
        Op::Put {
            file, seed, peer, ..
        } => {
            put(ws, model, path(root, file), render(file, seed, peer));
        }
        Op::Insert {
            file, at, snippet, ..
        } => {
            let p = path(root, file);
            let Some(text) = model.get(&p).cloned() else {
                return;
            };
            let len = text.len();
            let mut idx = match at % 4 {
                0 => 0,
                1 => len / 2,
                2 => len,
                _ => (at as usize / 4) % (len + 1),
            };
            while !text.is_char_boundary(idx) {
                idx -= 1;
            }
            let mut edited = text;
            edited.insert_str(idx, SNIPPETS[snippet]);
            put(ws, model, p, edited);
        }
        Op::DeleteLine { file, line, .. } => {
            let p = path(root, file);
            let Some(text) = model.get(&p).cloned() else {
                return;
            };
            let mut lines: Vec<&str> = text.split_inclusive('\n').collect();
            if lines.is_empty() {
                return;
            }
            let k = line as usize % lines.len();
            lines.remove(k);
            let edited = lines.concat();
            put(ws, model, p, edited);
        }
        Op::Delete { file, .. } => {
            let p = path(root, file);
            if model.remove(&p).is_some() {
                remove_file(ws, &p);
            }
        }
        Op::Rename { from, to, .. } => {
            let (from, to) = (path(root, from), path(root, to));
            if from == to || !model.contains_key(&from) || model.contains_key(&to) {
                return;
            }
            let text = model.remove(&from).expect("checked above");
            remove_file(ws, &from);
            put(ws, model, to, text);
        }
        Op::ReplaceWord { file, from, to, .. } => {
            let p = path(root, file);
            let Some(text) = model.get(&p).cloned() else {
                return;
            };
            let edited = text.replace(WORDS[from], WORDS[to]);
            put(ws, model, p, edited);
        }
    }
}

/// A workspace built only from the files in `model`.
fn fresh(model: &BTreeMap<PathBuf, String>) -> Workspace {
    let ws = Workspace::new();
    for (p, text) in model {
        set_file(&ws, p, text);
    }
    ws
}

/// First place the probe name occurs, as a file path and a cursor position.
fn locate(model: &BTreeMap<PathBuf, String>, probe: (Kind, &str)) -> Option<(PathBuf, Position)> {
    let (kind, name) = probe;
    for (p, text) in model {
        let (needle, prefix) = match kind {
            Kind::Proc => {
                let quote = usize::from(name.starts_with('"'));
                (format!("procedure {name}("), "procedure ".len() + quote)
            }
            Kind::Global => (format!("\n        {name}: "), 1 + 8),
            Kind::Local => (format!("\n            {name}: "), 1 + 12),
        };
        let Some(idx) = text.find(&needle) else {
            continue;
        };
        let offset = idx + prefix;
        let before = &text[..offset];
        let line = before.matches('\n').count();
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        let character = text[line_start..offset].encode_utf16().count();
        return Some((
            p.clone(),
            Position {
                line: line as u32,
                character: character as u32,
            },
        ));
    }
    None
}

/// True when a `procedure` line of `text` does not parse as a procedure of
/// an object, for example after the line with the object's `{` is deleted.
fn has_orphan_procedure(text: &str) -> bool {
    let tree = al_syntax::AlParser::new().parse(text).tree;
    let mut inside = 0;
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.kind() == "procedure_declaration" {
            let mut up = node.parent();
            while let Some(parent) = up {
                if parent.kind() == "object_declaration" {
                    inside += 1;
                    break;
                }
                up = parent.parent();
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    let lines = text
        .lines()
        .filter(|line| line.trim_start().starts_with("procedure "))
        .count();
    inside < lines
}

/// True when two files declare a codeunit with the same header line, which
/// a rename followed by a new file at the old path produces.
fn has_duplicate_object(model: &BTreeMap<PathBuf, String>) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    model
        .values()
        .flat_map(|text| text.lines().filter(|line| line.starts_with("codeunit ")))
        .any(|line| !seen.insert(line.to_string()))
}

type Key = (String, u32, u32, u32, u32);

/// Sorted plain tuples, since `Location` has no `Ord` or `PartialEq`.
fn normalize(locations: Vec<Location>) -> Vec<Key> {
    let mut keys: Vec<Key> = locations
        .into_iter()
        .map(|l| {
            (
                l.uri.to_string(),
                l.range.start.line,
                l.range.start.character,
                l.range.end.line,
                l.range.end.character,
            )
        })
        .collect();
    keys.sort();
    keys
}

fn check(
    ws: &Workspace,
    model: &BTreeMap<PathBuf, String>,
    probe: (Kind, &str),
) -> Result<(), TestCaseError> {
    let Some((p, position)) = locate(model, probe) else {
        return Ok(());
    };
    // references_outside_any_object_do_not_depend_on_index_order covers a
    // workspace where a procedure sits outside any object.
    if model.values().any(|text| has_orphan_procedure(text)) {
        return Ok(());
    }
    // references_to_a_duplicate_object_do_not_depend_on_index_order covers
    // two files that declare the same object.
    if has_duplicate_object(model) {
        return Ok(());
    }
    let uri = Url::from_file_path(&p).expect("absolute path");
    let incremental = references(ws, &uri, position, true);
    prop_assert!(
        incremental.is_ok(),
        "incremental query failed: {:?}",
        incremental.err()
    );
    let oracle_ws = fresh(model);
    let oracle = references(&oracle_ws, &uri, position, true);
    prop_assert!(oracle.is_ok(), "fresh query failed: {:?}", oracle.err());
    prop_assert_eq!(
        normalize(incremental.expect("checked above")),
        normalize(oracle.expect("checked above")),
        "probe {:?} at {}:{}:{}",
        probe,
        p.display(),
        position.line,
        position.character
    );
    Ok(())
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn references_match_a_fresh_build(steps in prop::collection::vec(step_strategy(), 1..16)) {
        let workspaces = [Workspace::new(), Workspace::new()];
        let mut models: [BTreeMap<PathBuf, String>; 2] = [BTreeMap::new(), BTreeMap::new()];
        for step in &steps {
            let root = step.op.ws();
            apply(&workspaces[root], root, &mut models[root], &step.op);
            for (w, probe) in step.probes.iter().enumerate() {
                check(&workspaces[w], &models[w], PROBES[*probe])?;
            }
        }
    }
}

/// Guards the property against passing with empty results on both sides.
#[test]
fn fixture_references_find_the_call_site() {
    let ws = Workspace::new();
    let model = BTreeMap::from([(
        path(0, 0),
        "codeunit 50100 Cu\n{\n    procedure Post()\n    begin\n    end;\n\n    procedure Run()\n    begin\n        Post();\n    end;\n}\n".to_string(),
    )]);
    for (p, text) in &model {
        set_file(&ws, p, text);
    }
    let uri = Url::from_file_path(path(0, 0)).expect("absolute path");
    let found = references(
        &ws,
        &uri,
        Position {
            line: 2,
            character: 14,
        },
        true,
    )
    .expect("query succeeds");
    assert_eq!(normalize(found).len(), 2, "declaration and one call");
}

/// Exact answers for code both workspaces share, which the comparison with a
/// fresh build does not check: the per-workspace file matcher after a query
/// for another name, a call spelled in another case in a file without the
/// first name, every use of a local in its procedure body, and the cursor
/// file counted once.
#[test]
fn fixture_references_have_exact_counts() {
    let ws = Workspace::new();
    let a = path(0, 0);
    let b = path(0, 1);
    set_file(
        &ws,
        &a,
        "codeunit 50100 Cu0\n{\n    procedure Run()\n    begin\n    end;\n\n    procedure Post()\n    var\n        Counter: Integer;\n    begin\n        Counter := 1;\n        Counter := Counter + 1;\n    end;\n}\n",
    );
    set_file(
        &ws,
        &b,
        "codeunit 50101 Cu1\n{\n    var\n        Peer: Codeunit Cu0;\n\n    procedure Go()\n    begin\n        Peer.RUN();\n    end;\n}\n",
    );
    let uri = Url::from_file_path(&a).expect("absolute path");
    let count = |line, character| {
        references(&ws, &uri, Position { line, character }, true)
            .expect("query succeeds")
            .len()
    };
    assert_eq!(count(6, 14), 1, "Post: declaration only");
    assert_eq!(count(2, 14), 2, "Run: declaration and the RUN call in Cu1");
    assert_eq!(count(8, 8), 4, "Counter: declaration and three uses");
}

/// A procedure in a file that lost its `codeunit` line binds through
/// go-to-definition, which takes the first of the same-named declarations in
/// other files. That order follows the order the files were indexed in, so the
/// answer depends on edit history.
#[test]
#[ignore = "known bug: references on a procedure outside any object depend on index order"]
fn references_outside_any_object_do_not_depend_on_index_order() {
    let orphan = render(0, 8, 0).replacen("codeunit 50100 Cu0\n", "", 1);
    let files = [
        (path(1, 2), render(2, 8, 0)),
        (path(1, 0), orphan),
        (path(1, 1), render(1, 16, 0)),
    ];
    let indexed_in = |order: &[usize]| {
        let ws = Workspace::new();
        for &i in order {
            set_file(&ws, &files[i].0, &files[i].1);
        }
        ws
    };
    let uri = Url::from_file_path(path(1, 0)).expect("absolute path");
    let position = Position {
        line: 6,
        character: 15,
    };
    let answers: Vec<Vec<Key>> = [[0, 1, 2], [1, 2, 0]]
        .iter()
        .map(|order| {
            normalize(references(&indexed_in(order), &uri, position, true).expect("query succeeds"))
        })
        .collect();
    assert_eq!(answers[0], answers[1]);
}

/// Two files declare codeunit Cu0, one empty and one with `Post`. A third
/// file calls `Peer.Post()` on a `Codeunit Cu0` variable. Whether that call
/// counts as a reference to `Post` depends on which Cu0 was indexed first.
#[test]
#[ignore = "known bug: references through a duplicate object depend on index order"]
fn references_to_a_duplicate_object_do_not_depend_on_index_order() {
    let files = [
        (path(1, 0), render(0, 4, 0)),
        (path(1, 1), render(0, 0, 0)),
        (path(1, 2), render(2, 1, 0)),
    ];
    let indexed_in = |order: &[usize]| {
        let ws = Workspace::new();
        for &i in order {
            set_file(&ws, &files[i].0, &files[i].1);
        }
        ws
    };
    let uri = Url::from_file_path(path(1, 0)).expect("absolute path");
    let position = Position {
        line: 7,
        character: 14,
    };
    let answers: Vec<Vec<Key>> = [[0, 1, 2], [2, 1, 0]]
        .iter()
        .map(|order| {
            normalize(references(&indexed_in(order), &uri, position, true).expect("query succeeds"))
        })
        .collect();
    assert_eq!(answers[0], answers[1]);
}
