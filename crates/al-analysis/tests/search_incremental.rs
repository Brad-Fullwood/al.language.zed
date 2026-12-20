//! Property test: workspace symbol search on two long-lived workspaces equals
//! search on fresh workspaces built from the same current files.
//!
//! The search reads the object index that each indexed file keeps, and the
//! index shares symbol snapshots between readers (commit 01d4f617). Two
//! workspaces, A and B, use the same paths with different content and
//! overlapping names. A random sequence of edits lands on one workspace at a
//! time. After each edit both workspaces are searched with a random query and
//! limit, and each full result list is compared with a search on a fresh
//! workspace built from that workspace's current files.
//!
//! The ranking sorts by rank, then name, then file path, then start byte. That
//! key is total, so the order never depends on edit history. The lists are
//! compared in order without sorting.
//!
//! Case count follows `PROPTEST_CASES` (default 64).

use al_analysis::queries::search::{workspace_search, workspace_search_children};
use al_workspace::Workspace;
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::path::PathBuf;

fn config() -> ProptestConfig {
    ProptestConfig {
        cases: std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(64),
        ..ProptestConfig::default()
    }
}

const PATHS: [&str; 5] = [
    "Posting.al",
    "Helper.al",
    "Sales.al",
    "Table.al",
    "Other.al",
];
const OBJECT_NAMES: [&str; 4] = [
    "\"Sales Post\"",
    "SalesPost",
    "\"Purch Post\"",
    "\"Post Helper\"",
];
const PROC_NAMES: [&str; 5] = ["Run", "RUN", "Post", "\"Calc Total\"", "\"calc total\""];
const PARAMS: [&str; 3] = ["", "X: Integer", "X: Integer; Y: Text"];
const FIELDS: [&str; 3] = ["\"No.\"", "Amount", "amount"];
const QUERIES: [&str; 17] = [
    "",
    "p",
    "P",
    "a",
    "r",
    "Pos",
    "post",
    "POST",
    "alc",
    "Run",
    "RUN",
    "Calc Total",
    "\"Calc Total\"",
    "calc total",
    "sales post",
    "SalesPost",
    "zzz",
];
const LIMITS: [usize; 3] = [1, 3, 100];

fn path(index: usize) -> PathBuf {
    PathBuf::from("/ws/src").join(PATHS[index % PATHS.len()])
}

fn procedure(name: usize, params: usize) -> String {
    format!(
        "    procedure {}({})\n    begin\n    end;\n",
        PROC_NAMES[name % PROC_NAMES.len()],
        PARAMS[params % PARAMS.len()]
    )
}

fn field(index: usize) -> String {
    format!(
        "    field({}; {}; Decimal) {{ }}\n",
        index + 1,
        FIELDS[index % FIELDS.len()]
    )
}

fn arb_member() -> impl Strategy<Value = String> {
    prop_oneof![
        (0..PROC_NAMES.len(), 0..PARAMS.len()).prop_map(|(n, p)| procedure(n, p)),
        (0..FIELDS.len()).prop_map(field),
    ]
}

fn arb_file() -> impl Strategy<Value = String> {
    (
        any::<bool>(),
        50100u32..50104,
        0..OBJECT_NAMES.len(),
        prop::collection::vec(arb_member(), 0..5),
    )
        .prop_map(|(codeunit, id, name, members)| {
            let keyword = if codeunit { "codeunit" } else { "table" };
            let mut text = format!("{keyword} {id} {}\n{{\n", OBJECT_NAMES[name]);
            for member in members {
                text.push_str(&member);
            }
            text.push_str("}\n");
            text
        })
}

/// Text inserted by an edit: whole members, a second object, and fragments
/// that break the syntax.
fn arb_snippet() -> impl Strategy<Value = String> {
    prop_oneof![
        arb_member(),
        Just("    procedure ".to_string()),
        Just("begin ".to_string()),
        Just("    end;\n".to_string()),
        Just("}\n".to_string()),
        Just("{\n".to_string()),
        Just("\"".to_string()),
        Just("// é 日 🎉\n".to_string()),
        Just("\n\n".to_string()),
        Just("codeunit 50199 \"Extra\"\n{\n}\n".to_string()),
    ]
}

#[derive(Debug, Clone, Copy)]
enum Place {
    Start,
    Middle,
    End,
    At(u16),
}

fn arb_place() -> impl Strategy<Value = Place> {
    prop_oneof![
        Just(Place::Start),
        Just(Place::Middle),
        Just(Place::End),
        any::<u16>().prop_map(Place::At),
    ]
}

/// A byte offset on a char boundary, so edits never split a character.
fn offset(text: &str, place: Place) -> usize {
    let raw = match place {
        Place::Start => 0,
        Place::Middle => text.len() / 2,
        Place::End => text.len(),
        Place::At(at) => usize::from(at) % (text.len() + 1),
    };
    let mut at = raw.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Byte offsets of the procedure declarations in a file.
fn procedure_starts(text: &str) -> Vec<usize> {
    text.match_indices("    procedure ")
        .map(|(at, _)| at)
        .collect()
}

#[derive(Debug, Clone)]
enum Op {
    /// Add a file, or replace its text.
    Put(usize, String),
    Insert(usize, Place, String),
    Delete(usize, Place, u8),
    Remove(usize),
    /// Move a file to another path (remove plus add).
    Rename(usize, usize),
    /// Change the object name in the header line.
    RenameObject(usize, usize),
    /// Remove the k-th procedure declaration, from its header to its `end;`.
    RemoveProcedure(usize, usize),
    /// Change the parameter list of the k-th procedure declaration.
    ChangeParams(usize, usize, usize),
    /// Insert `begin ` with no matching `end`, breaking the syntax.
    Break(usize, Place),
    /// Remove the first `begin ` inserted by `Break`.
    Repair(usize),
}

fn arb_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0..PATHS.len(), arb_file()).prop_map(|(p, text)| Op::Put(p, text)),
        3 => (0..PATHS.len(), arb_place(), arb_snippet()).prop_map(|(p, at, s)| Op::Insert(p, at, s)),
        2 => (0..PATHS.len(), arb_place(), 1u8..40).prop_map(|(p, at, n)| Op::Delete(p, at, n)),
        1 => (0..PATHS.len()).prop_map(Op::Remove),
        1 => (0..PATHS.len(), 0..PATHS.len()).prop_map(|(a, b)| Op::Rename(a, b)),
        1 => (0..PATHS.len(), 0..OBJECT_NAMES.len()).prop_map(|(p, n)| Op::RenameObject(p, n)),
        1 => (0..PATHS.len(), 0usize..8).prop_map(|(p, k)| Op::RemoveProcedure(p, k)),
        1 => (0..PATHS.len(), 0usize..8, 0..PARAMS.len())
            .prop_map(|(p, k, params)| Op::ChangeParams(p, k, params)),
        1 => (0..PATHS.len(), arb_place()).prop_map(|(p, at)| Op::Break(p, at)),
        1 => (0..PATHS.len()).prop_map(Op::Repair),
    ]
}

#[derive(Debug, Clone)]
struct Step {
    /// The workspace the edit lands on: 0 is A, 1 is B.
    ws: usize,
    op: Op,
    query: usize,
    limit: usize,
}

fn arb_step() -> impl Strategy<Value = Step> {
    (0..2usize, arb_op(), 0..QUERIES.len(), 0..LIMITS.len()).prop_map(|(ws, op, query, limit)| {
        Step {
            ws,
            op,
            query,
            limit,
        }
    })
}

fn put(ws: &Workspace, files: &mut BTreeMap<usize, String>, p: usize, text: String) {
    ws.file_index.add_file(path(p), text.clone());
    ws.mark_generation_changed();
    files.insert(p, text);
}

/// Replace the text of file `p` with `f(text)`. Does nothing when the file is
/// absent or `f` returns `None`.
fn edit(
    ws: &Workspace,
    files: &mut BTreeMap<usize, String>,
    p: usize,
    f: impl FnOnce(&str) -> Option<String>,
) {
    let Some(text) = files.get(&p) else { return };
    let Some(new) = f(text) else { return };
    put(ws, files, p, new);
}

/// Apply `op` to the live workspace and to the model of its files.
fn apply(ws: &Workspace, files: &mut BTreeMap<usize, String>, op: &Op) {
    match op {
        Op::Put(p, text) => put(ws, files, *p, text.clone()),
        Op::Insert(p, place, snippet) => edit(ws, files, *p, |t| {
            let mut out = t.to_string();
            out.insert_str(offset(t, *place), snippet);
            Some(out)
        }),
        Op::Delete(p, place, len) => edit(ws, files, *p, |t| {
            let start = offset(t, *place);
            let mut end = (start + usize::from(*len)).min(t.len());
            while !t.is_char_boundary(end) {
                end += 1;
            }
            Some(format!("{}{}", &t[..start], &t[end..]))
        }),
        Op::Remove(p) => {
            files.remove(p);
            ws.file_index.remove_file(&path(*p));
            ws.mark_generation_changed();
        }
        Op::Rename(from, to) => {
            if from == to {
                return;
            }
            let Some(text) = files.get(from).cloned() else {
                return;
            };
            apply(ws, files, &Op::Remove(*from));
            put(ws, files, *to, text);
        }
        Op::RenameObject(p, name) => edit(ws, files, *p, |t| {
            let (head, rest) = t.split_once('\n')?;
            let mut parts = head.splitn(3, ' ');
            let (keyword, id) = (parts.next()?, parts.next()?);
            parts.next()?;
            Some(format!(
                "{keyword} {id} {}\n{rest}",
                OBJECT_NAMES[*name % OBJECT_NAMES.len()]
            ))
        }),
        Op::RemoveProcedure(p, k) => edit(ws, files, *p, |t| {
            let starts = procedure_starts(t);
            if starts.is_empty() {
                return None;
            }
            let start = starts[k % starts.len()];
            let end = start + t[start..].find("    end;\n")? + "    end;\n".len();
            Some(format!("{}{}", &t[..start], &t[end..]))
        }),
        Op::ChangeParams(p, k, params) => edit(ws, files, *p, |t| {
            let starts = procedure_starts(t);
            if starts.is_empty() {
                return None;
            }
            let start = starts[k % starts.len()];
            let open = start + t[start..].find('(')?;
            let close = open + t[open..].find(')')?;
            Some(format!(
                "{}{}{}",
                &t[..=open],
                PARAMS[*params % PARAMS.len()],
                &t[close..]
            ))
        }),
        Op::Break(p, place) => edit(ws, files, *p, |t| {
            let mut out = t.to_string();
            out.insert_str(offset(t, *place), "begin ");
            Some(out)
        }),
        Op::Repair(p) => edit(ws, files, *p, |t| {
            let at = t.find("begin ")?;
            Some(format!("{}{}", &t[..at], &t[at + "begin ".len()..]))
        }),
    }
}

/// A workspace built only from `files`, with no edit history.
fn fresh(files: &BTreeMap<usize, String>) -> Workspace {
    let ws = Workspace::new();
    for (p, text) in files {
        ws.file_index.add_file(path(*p), text.clone());
    }
    ws.mark_generation_changed();
    ws
}

/// The full ordered result list, as (file, object) pairs.
fn results(ws: &Workspace, query: &str, limit: usize) -> Vec<(PathBuf, String)> {
    workspace_search(ws, query, limit)
        .into_iter()
        .map(|hit| (hit.file_path, format!("{:?}", hit.info)))
        .collect()
}

/// The full ordered member result list. Members come from the symbol
/// snapshot each indexed file keeps.
fn child_results(ws: &Workspace, query: &str, limit: usize) -> Vec<String> {
    workspace_search_children(ws, query, limit)
        .into_iter()
        .map(|hit| {
            format!(
                "{} {} {:?} {:?} {}",
                hit.file_path.display(),
                hit.name,
                hit.kind,
                hit.range,
                hit.container_name
            )
        })
        .collect()
}

fn check(
    live: &Workspace,
    built: &Workspace,
    label: &str,
    query: &str,
    limit: usize,
) -> Result<(), TestCaseError> {
    prop_assert_eq!(
        results(live, query, limit),
        results(built, query, limit),
        "workspace {} query {:?} limit {}",
        label,
        query,
        limit
    );
    prop_assert_eq!(
        child_results(live, query, limit),
        child_results(built, query, limit),
        "members, workspace {} query {:?} limit {}",
        label,
        query,
        limit
    );
    Ok(())
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn long_lived_search_matches_a_fresh_workspace(
        steps in prop::collection::vec(arb_step(), 1..25),
    ) {
        let labels = ["A", "B"];
        let live = [Workspace::new(), Workspace::new()];
        let mut files: [BTreeMap<usize, String>; 2] = [BTreeMap::new(), BTreeMap::new()];
        for step in &steps {
            apply(&live[step.ws], &mut files[step.ws], &step.op);
            let built = [fresh(&files[0]), fresh(&files[1])];
            let query = QUERIES[step.query];
            let limit = LIMITS[step.limit];
            // Both workspaces are searched after each edit. The order
            // alternates by step, so neither one is always searched first.
            let order = if step.query % 2 == 0 {
                [step.ws, 1 - step.ws]
            } else {
                [1 - step.ws, step.ws]
            };
            for ws in order {
                check(&live[ws], &built[ws], labels[ws], query, limit)?;
            }
            // Search reads symbol snapshots by path, so a snapshot left for
            // a removed file is not visible in results. Check it directly.
            for (p, _) in PATHS.iter().enumerate() {
                prop_assert_eq!(
                    live[step.ws].file_index.cached_symbol_entry(&path(p)).is_some(),
                    files[step.ws].contains_key(&p),
                    "symbol snapshot for {}", PATHS[p]
                );
            }
        }
        for ws in 0..2 {
            let built = fresh(&files[ws]);
            for query in QUERIES {
                for limit in LIMITS {
                    check(&live[ws], &built, labels[ws], query, limit)?;
                }
            }
        }
    }
}

/// Exact answers for code both workspaces share: an upper case query finds a
/// mixed case object and procedure.
#[test]
fn fixture_search_ignores_query_case() {
    let ws = Workspace::new();
    let mut files = BTreeMap::new();
    put(
        &ws,
        &mut files,
        0,
        "codeunit 50100 PostCu\n{\n    procedure PostLine()\n    begin\n    end;\n}\n".to_string(),
    );
    assert_eq!(results(&ws, "POSTCU", 10).len(), 1, "object PostCu");
    assert_eq!(
        child_results(&ws, "POSTLINE", 10).len(),
        1,
        "procedure PostLine"
    );
}
