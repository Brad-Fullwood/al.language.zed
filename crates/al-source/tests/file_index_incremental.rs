//! Property test: a `FileIndex` kept up to date edit by edit equals one built
//! fresh from the final files.
//!
//! The index keeps the owners of each procedure name between edits and only
//! rescans them when the edited file owned procedures before. It groups the
//! overloads of a file in one pass and drops names the file no longer
//! declares. Symbol readers share an `Arc` snapshot that a reindex replaces.
//! The operations below add, change, remove and rename files whose
//! procedures share names (with case and quoting variants) across files,
//! insert and delete text at the start, middle and end of a file, and break
//! and repair the syntax.
//!
//! Case count follows `PROPTEST_CASES` (default 64).

use al_source::file_index::FileIndex;
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn config() -> ProptestConfig {
    ProptestConfig {
        cases: std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(64),
        ..ProptestConfig::default()
    }
}

const PATHS: [&str; 5] = ["A.al", "B.al", "C.al", "D.al", "E.al"];
const NAMES: [&str; 6] = [
    "Run",
    "RUN",
    "Post",
    "\"Calc Total\"",
    "\"calc total\"",
    "OnBefore",
];
const PARAMS: [&str; 4] = ["", "X: Integer", "X: Integer; Y: Text", "var Z: Decimal"];

fn path(index: usize) -> PathBuf {
    PathBuf::from("/ws/src").join(PATHS[index % PATHS.len()])
}

fn procedure(name: usize, params: usize) -> String {
    format!(
        "    procedure {}({})\n    begin\n    end;\n",
        NAMES[name % NAMES.len()],
        PARAMS[params % PARAMS.len()]
    )
}

fn file_text(id: u32, procedures: &[(usize, usize)], event: bool) -> String {
    let mut text = format!("codeunit {id} \"Unit {id}\"\n{{\n");
    for &(name, params) in procedures {
        text.push_str(&procedure(name, params));
    }
    if event {
        text.push_str(
            "    [IntegrationEvent(false, false)]\n    procedure OnBefore()\n    begin\n    end;\n",
        );
    }
    text.push_str("}\n");
    text
}

fn arb_file() -> impl Strategy<Value = String> {
    (
        50100u32..50110,
        prop::collection::vec((0usize..NAMES.len(), 0usize..PARAMS.len()), 0..5),
        any::<bool>(),
    )
        .prop_map(|(id, procedures, event)| file_text(id, &procedures, event))
}

/// Text inserted by an edit: whole procedures, fragments that break the
/// syntax, and fragments that repair it.
fn arb_snippet() -> impl Strategy<Value = String> {
    prop_oneof![
        (0usize..NAMES.len(), 0usize..PARAMS.len()).prop_map(|(n, p)| procedure(n, p)),
        Just("    procedure ".to_string()),
        Just("begin ".to_string()),
        Just("    end;\n".to_string()),
        Just("}\n".to_string()),
        Just("{\n".to_string()),
        Just("\"".to_string()),
        Just("// é 日 🎉\n".to_string()),
        Just("\n\n".to_string()),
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

#[derive(Debug, Clone)]
enum Op {
    Put(usize, String),
    Insert(usize, Place, String),
    Delete(usize, Place, u8),
    Remove(usize),
    Rename(usize, usize),
}

fn arb_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0..PATHS.len(), arb_file()).prop_map(|(p, text)| Op::Put(p, text)),
        3 => (0..PATHS.len(), arb_place(), arb_snippet()).prop_map(|(p, at, s)| Op::Insert(p, at, s)),
        2 => (0..PATHS.len(), arb_place(), 1u8..40).prop_map(|(p, at, n)| Op::Delete(p, at, n)),
        1 => (0..PATHS.len()).prop_map(Op::Remove),
        1 => (0..PATHS.len(), 0..PATHS.len()).prop_map(|(a, b)| Op::Rename(a, b)),
    ]
}

/// Apply `op` to the model of the files and to `index`.
fn apply(index: &FileIndex, files: &mut BTreeMap<usize, String>, op: &Op) {
    match op {
        Op::Put(p, text) => {
            files.insert(*p, text.clone());
            index.add_file(path(*p), text.clone());
        }
        Op::Insert(p, place, snippet) => {
            let Some(text) = files.get_mut(p) else { return };
            let at = offset(text, *place);
            text.insert_str(at, snippet);
            index.add_file(path(*p), text.clone());
        }
        Op::Delete(p, place, len) => {
            let Some(text) = files.get_mut(p) else { return };
            let start = offset(text, *place);
            let mut end = (start + usize::from(*len)).min(text.len());
            while !text.is_char_boundary(end) {
                end += 1;
            }
            text.replace_range(start..end, "");
            index.add_file(path(*p), text.clone());
        }
        Op::Remove(p) => {
            files.remove(p);
            index.remove_file(&path(*p));
        }
        Op::Rename(from, to) => {
            if from == to {
                return;
            }
            let Some(text) = files.remove(from) else {
                return;
            };
            index.remove_file(&path(*from));
            files.insert(*to, text.clone());
            index.add_file(path(*to), text);
        }
    }
}

fn fresh(files: &BTreeMap<usize, String>) -> FileIndex {
    let index = FileIndex::new();
    for (p, text) in files {
        index.add_file(path(*p), text.clone());
    }
    index
}

type Owners = BTreeMap<String, BTreeMap<PathBuf, Vec<String>>>;

/// Procedure owners by name, then by file. The order of files under a name
/// follows the edit history, so it is sorted. The order of the overloads in
/// one file is the order of the source and is kept.
fn owners(index: &FileIndex) -> Owners {
    let mut out = Owners::new();
    for entry in index.procedures.iter() {
        let by_file = out.entry(entry.key().clone()).or_default();
        for info in entry.value() {
            by_file
                .entry(info.file.clone())
                .or_default()
                .push(format!("{:?}", info.selection_range));
        }
    }
    out
}

fn symbols(index: &FileIndex, path: &Path) -> Option<String> {
    index
        .cached_symbol_entry(path)
        .map(|symbols| format!("{symbols:?}"))
}

fn assert_same(
    incremental: &FileIndex,
    files: &BTreeMap<usize, String>,
) -> Result<(), TestCaseError> {
    let fresh = fresh(files);
    prop_assert_eq!(owners(incremental), owners(&fresh), "procedure owners");
    for p in 0..PATHS.len() {
        let path = path(p);
        prop_assert_eq!(
            incremental.procedures_snapshot(&path),
            fresh.procedures_snapshot(&path),
            "procedure names of {:?}",
            path
        );
        prop_assert_eq!(
            symbols(incremental, &path),
            symbols(&fresh, &path),
            "symbols of {:?}",
            path
        );
        prop_assert_eq!(incremental.get_content(&path), fresh.get_content(&path));
        prop_assert_eq!(
            format!("{:?}", incremental.object_infos_in(&path)),
            format!("{:?}", fresh.object_infos_in(&path))
        );
    }
    for name in NAMES {
        let key = name.trim_matches('"').to_lowercase();
        let found = |index: &FileIndex| {
            index.lookup_procedures(&key).map(|infos| {
                let mut files: Vec<_> = infos.into_iter().map(|info| info.file).collect();
                files.sort();
                files
            })
        };
        prop_assert_eq!(found(incremental), found(&fresh), "lookup of {}", key);
    }
    Ok(())
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn incremental_index_matches_a_fresh_build(ops in prop::collection::vec(arb_op(), 1..30)) {
        let index = FileIndex::new();
        let mut files = BTreeMap::new();
        for op in &ops {
            // A reader holding the symbols of the file before the edit keeps
            // that snapshot.
            let target = match op {
                Op::Put(p, _) | Op::Insert(p, ..) | Op::Delete(p, ..) | Op::Remove(p) => Some(*p),
                Op::Rename(from, _) => Some(*from),
            };
            let before = target.and_then(|p| index.cached_symbol_entry(&path(p)).map(|s| (p, s)));
            let before_text = target.and_then(|p| files.get(&p).cloned());
            apply(&index, &mut files, op);
            if let (Some((p, snapshot)), Some(text)) = (before, before_text) {
                let old = FileIndex::new();
                old.add_file(path(p), text);
                prop_assert_eq!(
                    format!("{snapshot:?}"),
                    symbols(&old, &path(p)).unwrap(),
                    "a held snapshot changed under its reader"
                );
            }
        }
        assert_same(&index, &files)?;
    }

    /// Writers on different files run at the same time, as the workspace
    /// scan and editor updates do. Each thread owns some of the paths.
    #[test]
    fn concurrent_writers_on_different_files_match_a_fresh_build(
        ops in prop::collection::vec(arb_op(), 1..40),
        threads in 2usize..4,
    ) {
        let index = FileIndex::new();
        let lanes: Vec<Vec<Op>> = (0..threads)
            .map(|lane| {
                ops.iter()
                    .filter(|op| match op {
                        Op::Put(p, _) | Op::Insert(p, ..) | Op::Delete(p, ..) | Op::Remove(p) => {
                            p % threads == lane
                        }
                        Op::Rename(..) => false,
                    })
                    .cloned()
                    .collect()
            })
            .collect();
        let models: Vec<BTreeMap<usize, String>> = std::thread::scope(|scope| {
            let handles: Vec<_> = lanes
                .iter()
                .map(|lane| {
                    let index = &index;
                    scope.spawn(move || {
                        let mut files = BTreeMap::new();
                        for op in lane {
                            apply(index, &mut files, op);
                        }
                        files
                    })
                })
                .collect();
            handles.into_iter().map(|handle| handle.join().unwrap()).collect()
        });
        let files: BTreeMap<usize, String> = models.into_iter().flatten().collect();
        assert_same(&index, &files)?;
    }

    /// Two writers publish the same file at the same time. The index then
    /// holds exactly one of the two versions.
    #[test]
    fn concurrent_writers_on_one_file_leave_one_version(
        first in arb_file(),
        second in arb_file(),
        other in arb_file(),
        start_with_procedures in any::<bool>(),
    ) {
        let index = FileIndex::new();
        let mut base = BTreeMap::new();
        base.insert(1usize, other.clone());
        index.add_file(path(1), other);
        if start_with_procedures {
            let text = file_text(50100, &[(0, 0), (2, 1)], false);
            base.insert(0usize, text.clone());
            index.add_file(path(0), text);
        }
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for text in [&first, &second] {
                let (index, barrier) = (&index, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    index.add_file(path(0), text.clone());
                });
            }
        });
        let mut with_first = base.clone();
        with_first.insert(0, first.clone());
        let mut with_second = base;
        with_second.insert(0, second.clone());
        let held = index.get_content(&path(0));
        let files = if held.as_deref() == Some(first.as_str()) { with_first } else { with_second };
        assert_same(&index, &files)?;
    }
}

/// Two writers of one path used to interleave their map writes and leave
/// the text of one version with the objects of the other.
#[test]
fn two_writers_of_one_file_leave_matching_text_and_objects() {
    let first = file_text(50101, &[(0, 0), (2, 1), (3, 2)], true);
    let second = file_text(50102, &[(1, 0)], false);
    for _ in 0..500 {
        let index = FileIndex::new();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for text in [&first, &second] {
                let (index, barrier) = (&index, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    index.add_file(path(0), text.clone());
                });
            }
        });
        let held = index.get_content(&path(0)).expect("content");
        let id = index.object_infos_in(&path(0))[0].id;
        let expected = if held == first { 50101 } else { 50102 };
        assert_eq!(id, Some(expected), "objects of the other version");
        assert_eq!(
            symbols(&index, &path(0)),
            symbols(&fresh(&BTreeMap::from([(0, held)])), &path(0))
        );
    }
}
