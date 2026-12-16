//! Replays the server results of `tests/fixtures/builtins_server.txt`,
//! `tests/fixtures/runtime_server.txt` and `tests/fixtures/checks_server.txt`
//! through the interpreter. Each row is one
//! AL procedure that sets `Res: Text`, and the tables, enums and codeunits the
//! rows name are in `tests/fixtures/runtime_server_objects.al`. A row whose
//! local result differs from the server's must be listed under `differ` in
//! `tests/fixtures/builtins_open.txt`, and a row the runtime reports as not run
//! locally (the tagged gap) under `gap`, and an error row whose text matches
//! while the local error carries no code under `no-code`. A listed row that matches, or that
//! changes from one kind to the other, fails the test, so that file is the
//! list of open items. An error matches when its text and its code are the
//! server's. A second test checks that every builtin the dispatch knows has a
//! passing server row (a row that matches) or a `no-server-row` entry in the
//! same file.
//!
//! Server checks that need a test runner or a second session cannot be
//! replayed here. They are pinned by these tests:
//! - S6 and the T8 test runner rows (asserterror around an unhandled Confirm,
//!   Message or StrMenu, the ConfirmHandler question text, globals of a test
//!   codeunit across test methods, asserterror with no error inside a test):
//!   `unhandled_ui_errors_follow_the_server_text` in `dispatch/routing.rs` and
//!   the router tests of `al-test` that route an unhandled UI call.
//! - S1 cases with local procedures of the probe codeunit (S1-1 to S1-3, S1-7,
//!   S1-8): `try_function_tests.rs`.
//! - S5 and D4, D5 (rows changed during a loop): `records_tests.rs`.
//! - D7 (recursion depth): `gap_tests.rs`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::interpreter::dispatch::{dispatch_call, DispatchCtx, GLOBAL_BUILTINS};
use crate::interpreter::enums::ENUM_METHODS;
use crate::interpreter::json::{
    JSON_ARRAY_METHODS, JSON_COMMON_METHODS, JSON_OBJECT_METHODS, JSON_TOKEN_METHODS,
    JSON_VALUE_METHODS,
};
use crate::interpreter::records::{
    DICTIONARY_METHODS, LIST_METHODS, RECORD_METHODS, TEXTBUILDER_METHODS, TEXT_METHODS,
};
use crate::interpreter::scope::Eval;
use crate::interpreter::value::{Value, ERROR_TYPE_UNSUPPORTED};
use crate::test_support::MockSource as Workspace;

/// The fixture files, each with its own locals.
const SERVER_FILES: &[&str] = &[
    include_str!("../../tests/fixtures/builtins_server.txt"),
    include_str!("../../tests/fixtures/runtime_server.txt"),
    include_str!("../../tests/fixtures/checks_server.txt"),
];
const OPEN_ITEMS: &str = include_str!("../../tests/fixtures/builtins_open.txt");
/// The objects the server probe declared next to its cases.
const SERVER_OBJECTS: &str = include_str!("../../tests/fixtures/runtime_server_objects.al");

#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Ok(String),
    /// The error text and its code. A local error with no code has `None`.
    Error(String, Option<String>),
    /// A local tagged gap: the runtime reports the test as not run locally.
    Gap(String),
}

impl Outcome {
    /// Whether the local result matches this server result: the same value,
    /// or the same error text with the same code.
    fn matched_by(&self, local: &Outcome) -> bool {
        match (self, local) {
            (Outcome::Ok(server), Outcome::Ok(local)) => server == local,
            (Outcome::Error(server, server_code), Outcome::Error(local, local_code)) => {
                server == local && local_code == server_code
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Outcome::Ok(text) => write!(f, "ok {text:?}"),
            Outcome::Error(text, Some(code)) => write!(f, "error {text:?} {code}"),
            Outcome::Error(text, None) => write!(f, "error {text:?} (no code)"),
            Outcome::Gap(text) => write!(f, "not run locally: {text:?}"),
        }
    }
}

struct Row {
    id: String,
    statements: String,
    server: Outcome,
    /// `(name, declaration)` of each local of the row's fixture file.
    locals: Arc<Vec<(String, String)>>,
}

struct Fixture {
    rows: Vec<Row>,
}

fn parse_json_string(text: &str) -> (String, &str) {
    let mut stream = serde_json::Deserializer::from_str(text).into_iter::<String>();
    let value = stream
        .next()
        .expect("a JSON string")
        .expect("a valid JSON string");
    let rest = &text[stream.byte_offset()..];
    (value, rest)
}

fn fixture() -> Fixture {
    let mut rows = Vec::new();
    for file in SERVER_FILES {
        let mut locals = Vec::new();
        for line in file.lines() {
            if let Some(local) = line.strip_prefix("# local ") {
                let name = local.split(':').next().expect("a local name").trim();
                locals.push((name.to_string(), local.to_string()));
            }
        }
        let locals = Arc::new(locals);
        for line in file.lines() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let mut fields = line.splitn(3, '\t');
            let id = fields.next().expect("an id").to_string();
            let statements = fields.next().expect("statements").to_string();
            let outcome = fields.next().expect("an outcome");
            let server = if let Some(rest) = outcome.strip_prefix("ok ") {
                let (text, rest) = parse_json_string(rest);
                assert!(rest.trim().is_empty(), "row {id}: text after the result");
                Outcome::Ok(text)
            } else if let Some(rest) = outcome.strip_prefix("error ") {
                let (text, rest) = parse_json_string(rest);
                let code = rest.trim();
                assert!(
                    !code.is_empty() && !code.contains(char::is_whitespace),
                    "row {id}: an error needs one code after its text"
                );
                Outcome::Error(text, Some(code.to_string()))
            } else {
                panic!("row {id}: unknown outcome {outcome}");
            };
            rows.push(Row {
                id,
                statements,
                server,
                locals: locals.clone(),
            });
        }
    }
    Fixture { rows }
}

/// The `differ`, `gap` and `no-server-row` entries of `builtins_open.txt`.
struct OpenItems {
    differ: BTreeMap<String, String>,
    gap: BTreeMap<String, String>,
    no_code: BTreeMap<String, String>,
    no_server_row: BTreeMap<String, String>,
}

fn open_items() -> OpenItems {
    let mut differ = BTreeMap::new();
    let mut gap = BTreeMap::new();
    let mut no_code = BTreeMap::new();
    let mut no_server_row = BTreeMap::new();
    for line in OPEN_ITEMS.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let mut fields = line.splitn(3, '\t');
        let kind = fields.next().expect("a kind");
        let key = fields.next().expect("a key").to_string();
        let reason = fields.next().unwrap_or_default().to_string();
        assert!(!reason.trim().is_empty(), "{kind} {key} needs a reason");
        let target = match kind {
            "differ" => &mut differ,
            "gap" => &mut gap,
            "no-code" => &mut no_code,
            "no-server-row" => &mut no_server_row,
            other => panic!("unknown entry kind {other}"),
        };
        assert!(target.insert(key.clone(), reason).is_none(), "{key} twice");
    }
    OpenItems {
        differ,
        gap,
        no_code,
        no_server_row,
    }
}

/// Words the statements contain, lower case, for picking the locals they use.
fn words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn procedure_name(index: usize) -> String {
    format!("C{:03}", index + 1)
}

/// One codeunit with a procedure per row. A procedure declares only the
/// locals its statements name: the server declared all of them, and an
/// unused local changes nothing there.
fn cases_codeunit(fixture: &Fixture) -> String {
    let mut source = String::from("codeunit 50175 \"Chk Builtin Cases\"\n{\n");
    for (index, row) in fixture.rows.iter().enumerate() {
        let used = words(&row.statements);
        source.push_str(&format!(
            "    procedure {}() Res: Text\n",
            procedure_name(index)
        ));
        let declared: Vec<&String> = row
            .locals
            .iter()
            .filter(|(name, _)| used.contains(&name.to_ascii_lowercase()))
            .map(|(_, declaration)| declaration)
            .collect();
        if !declared.is_empty() {
            source.push_str("    var\n");
            for declaration in declared {
                source.push_str(&format!("        {declaration}\n"));
            }
        }
        source.push_str(&format!(
            "    begin\n        {}\n    end;\n\n",
            row.statements
        ));
        // The row's error as asserterror catches it, read back the way the
        // server probe read it.
        source.push_str(&format!(
            "    procedure {}() Res: Text\n    begin\n        asserterror {}();\n        \
             Res := GetLastErrorText() + '|' + GetLastErrorCode();\n    end;\n\n",
            caught_procedure_name(index),
            procedure_name(index)
        ));
    }
    source.push_str("}\n");
    source
}

fn caught_procedure_name(index: usize) -> String {
    format!("E{:03}", index + 1)
}

fn cases_workspace(fixture: &Fixture) -> Arc<Workspace> {
    let workspace = Arc::new(Workspace::new());
    workspace.file_index.add_file(
        std::path::PathBuf::from("/ws/ServerObjects.al"),
        SERVER_OBJECTS.to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/ws/ChkBuiltinCases.al"),
        cases_codeunit(fixture),
    );
    workspace
}

fn local_outcomes(fixture: &Fixture) -> Vec<Outcome> {
    let workspace = cases_workspace(fixture);
    (0..fixture.rows.len())
        .map(|index| {
            let mut ctx = DispatchCtx::new_with_records(workspace.clone(), Default::default());
            match dispatch_call(
                Some("Chk Builtin Cases"),
                &procedure_name(index),
                vec![],
                &mut ctx,
            ) {
                Eval::Normal(Value::Text(text) | Value::Code(text))
                | Eval::Exit(Value::Text(text) | Value::Code(text)) => Outcome::Ok(text),
                Eval::Error(error)
                    if error.error_type.as_deref() == Some(ERROR_TYPE_UNSUPPORTED) =>
                {
                    Outcome::Gap(error.message)
                }
                Eval::Error(error) => Outcome::Error(error.message, error.code),
                other => Outcome::Error(format!("the procedure ended with {other:?}"), None),
            }
        })
        .collect()
}

/// Each error row whose local error matches the server's: `asserterror`
/// catches it, and `GetLastErrorText` and `GetLastErrorCode` give the text
/// and code the server probe read after the same error.
#[test]
fn every_matching_error_row_is_caught_by_asserterror_with_its_code() {
    let fixture = fixture();
    let workspace = cases_workspace(&fixture);
    let mut checked = 0;
    for (index, (row, local)) in fixture
        .rows
        .iter()
        .zip(local_outcomes(&fixture))
        .enumerate()
    {
        let run_assertion = || {
            let mut ctx = DispatchCtx::new_with_records(workspace.clone(), Default::default());
            dispatch_call(
                Some("Chk Builtin Cases"),
                &caught_procedure_name(index),
                vec![],
                &mut ctx,
            )
        };
        if let Outcome::Gap(reason) = &local {
            let Eval::Error(error) = run_assertion() else {
                panic!("{}: asserterror swallowed {reason}", row.id)
            };
            assert_eq!(
                error.error_type.as_deref(),
                Some(ERROR_TYPE_UNSUPPORTED),
                "{}",
                row.id
            );
            assert_eq!(&error.message, reason, "{}", row.id);
            continue;
        }
        let Outcome::Error(text, Some(code)) = &row.server else {
            continue;
        };
        if !row.server.matched_by(&local) {
            continue;
        }
        match run_assertion() {
            Eval::Normal(Value::Text(result)) | Eval::Exit(Value::Text(result)) => {
                assert_eq!(result, format!("{text}|{code}"), "row {}", row.id)
            }
            other => panic!("row {}: asserterror gave {other:?}", row.id),
        }
        checked += 1;
    }
    assert!(checked >= 108, "only {checked} error rows were checked");
}

#[test]
fn every_server_row_matches_or_is_listed_as_an_open_difference() {
    let fixture = fixture();
    let open = open_items();
    assert_eq!(
        fixture.rows.len(),
        674,
        "review fixture coverage when adding a capture"
    );
    assert!(
        open.differ.is_empty(),
        "a supported result must match the capture"
    );
    assert!(
        open.no_code.is_empty(),
        "a supported error must include its code"
    );
    let ids: BTreeSet<&str> = fixture.rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids.len(), fixture.rows.len(), "fixture ids are unique");
    for id in open
        .differ
        .keys()
        .chain(open.gap.keys())
        .chain(open.no_code.keys())
    {
        assert!(ids.contains(id.as_str()), "open entry {id} has no row");
    }
    let mut unlisted = Vec::new();
    let mut stale = Vec::new();
    for (row, local) in fixture.rows.iter().zip(local_outcomes(&fixture)) {
        let same = row.server.matched_by(&local);
        let gap = matches!(local, Outcome::Gap(_));
        let code_only = matches!(
            (&row.server, &local),
            (Outcome::Error(server, Some(_)), Outcome::Error(text, None)) if server == text
        );
        let kind = if gap {
            "gap"
        } else if same {
            "match"
        } else if code_only {
            "no-code"
        } else {
            "differ"
        };
        let listed: Vec<&str> = [
            ("differ", &open.differ),
            ("gap", &open.gap),
            ("no-code", &open.no_code),
        ]
        .into_iter()
        .filter(|(_, entries)| entries.contains_key(&row.id))
        .map(|(name, _)| name)
        .collect();
        assert!(listed.len() <= 1, "{} is listed as {listed:?}", row.id);
        let listed_kind = listed.first().copied().unwrap_or("match");
        if kind != listed_kind {
            let entry = format!(
                "{} (now {kind}, listed {listed_kind})\n    AL: {}\n    server: {}\n    local:  {}",
                row.id, row.statements, row.server, local
            );
            if listed_kind == "match" {
                unlisted.push(entry);
            } else {
                stale.push(entry);
            }
        }
    }
    assert!(
        unlisted.is_empty() && stale.is_empty(),
        "{} rows are not listed with the kind they have:\n{}\n{} listed rows have another kind now:\n{}",
        unlisted.len(),
        unlisted.join("\n"),
        stale.len(),
        stale.join("\n")
    );
    eprintln!(
        "{} of {} server rows differ, {} match in text with no local code, {} are not run locally (tagged gap)",
        open.differ.len(),
        fixture.rows.len(),
        open.no_code.len(),
        open.gap.len()
    );
}

/// The family of each fixture local whose methods the coverage test counts.
fn local_family(fixture_local: &str) -> Option<&'static str> {
    let declared = fixture_local.split_once(':')?.1.trim().to_ascii_lowercase();
    let family = if declared.starts_with("list of") {
        "list"
    } else if declared.starts_with("dictionary of") {
        "dictionary"
    } else if declared.starts_with("textbuilder") {
        "textbuilder"
    } else if declared.starts_with("text") || declared.starts_with("code") {
        "text"
    } else if declared.starts_with("jsonobject") {
        "jsonobject"
    } else if declared.starts_with("jsonarray") {
        "jsonarray"
    } else if declared.starts_with("jsontoken") {
        "jsontoken"
    } else if declared.starts_with("jsonvalue") {
        "jsonvalue"
    } else if declared.starts_with("enum") {
        "enum"
    } else if declared.starts_with("record") {
        "record"
    } else {
        return None;
    };
    Some(family)
}

/// Global builtins AL calls without parentheses.
const NILADIC_BUILTINS: &[&str] = &["today", "time", "workdate", "currentdatetime"];

/// `family.method` for each method call on a fixture local, and
/// `global.name` for each call the statements make outside a method call,
/// counted from the rows whose local result matches the server.
fn covered_names(fixture: &Fixture, passing: &BTreeSet<&str>) -> BTreeSet<String> {
    let mut covered = BTreeSet::new();
    for row in fixture
        .rows
        .iter()
        .filter(|row| passing.contains(row.id.as_str()))
    {
        let families: BTreeMap<String, &str> = row
            .locals
            .iter()
            .filter_map(|(name, declaration)| {
                Some((name.to_ascii_lowercase(), local_family(declaration)?))
            })
            .collect();
        let text = row.statements.to_ascii_lowercase();
        let chars: Vec<char> = text.chars().collect();
        let mut index = 0;
        while index < chars.len() {
            if !chars[index].is_alphanumeric() {
                index += 1;
                continue;
            }
            let start = index;
            while index < chars.len() && chars[index].is_alphanumeric() {
                index += 1;
            }
            let word: String = chars[start..index].iter().collect();
            let after_dot = start > 0 && chars[start - 1] == '.';
            if after_dot {
                let receiver_end = start - 1;
                let mut receiver_start = receiver_end;
                while receiver_start > 0 && chars[receiver_start - 1].is_alphanumeric() {
                    receiver_start -= 1;
                }
                let receiver: String = chars[receiver_start..receiver_end].iter().collect();
                if let Some(family) = families.get(&receiver) {
                    covered.insert(format!("{family}.{word}"));
                    if family.starts_with("json") {
                        covered.insert(format!("json.{word}"));
                    }
                }
            } else if chars.get(index) == Some(&'(') || NILADIC_BUILTINS.contains(&word.as_str()) {
                covered.insert(format!("global.{word}"));
            }
        }
    }
    covered
}

#[test]
fn every_dispatched_builtin_has_a_server_row_or_an_entry() {
    let fixture = fixture();
    let open = open_items();
    let passing: BTreeSet<&str> = fixture
        .rows
        .iter()
        .zip(local_outcomes(&fixture))
        .filter(|(row, local)| row.server.matched_by(local))
        .map(|(row, _)| row.id.as_str())
        .collect();
    let covered = covered_names(&fixture, &passing);
    let mut known: Vec<String> = Vec::new();
    for (family, names) in [
        ("global", GLOBAL_BUILTINS),
        ("list", LIST_METHODS),
        ("text", TEXT_METHODS),
        ("textbuilder", TEXTBUILDER_METHODS),
        ("dictionary", DICTIONARY_METHODS),
        ("enum", ENUM_METHODS),
        ("record", RECORD_METHODS),
        ("json", JSON_COMMON_METHODS),
        ("jsonobject", JSON_OBJECT_METHODS),
        ("jsonarray", JSON_ARRAY_METHODS),
        ("jsontoken", JSON_TOKEN_METHODS),
        ("jsonvalue", JSON_VALUE_METHODS),
    ] {
        known.extend(names.iter().map(|name| format!("{family}.{name}")));
    }
    let missing: Vec<&String> = known
        .iter()
        .filter(|key| !covered.contains(*key) && !open.no_server_row.contains_key(*key))
        .collect();
    let stale: Vec<&String> = open
        .no_server_row
        .keys()
        .filter(|key| covered.contains(*key) || !known.contains(key))
        .collect();
    assert!(
        missing.is_empty() && stale.is_empty(),
        "builtins with no server row and no entry: {missing:?}\nentries that have a row now or name no builtin: {stale:?}"
    );
}

/// Clocks, random draws and GUIDs cannot be compared with a literal captured
/// on another machine. Exercise the public AL dispatch for each property.
mod properties {
    use super::*;
    use crate::interpreter::dispatch::test_support::{ctx, ok};
    use crate::interpreter::value::{AL_EPOCH_TO_UNIX_DAYS, MS_PER_DAY};
    use proptest::prelude::*;

    fn call(ctx: &mut DispatchCtx, name: &str, args: Vec<Value>) -> Value {
        ok(dispatch_call(None, name, args, ctx))
    }

    fn utc_now() -> i64 {
        let elapsed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        AL_EPOCH_TO_UNIX_DAYS * MS_PER_DAY + elapsed.as_millis() as i64
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn seeded_draws_repeat_in_bounds(seed in any::<i32>(), bound in 1..=i32::MAX) {
            let mut ctx = ctx();
            let mut draw = || {
                call(&mut ctx, "Randomize", vec![Value::Integer(seed.into())]);
                (0..16).map(|_| {
                    let value = call(&mut ctx, "Random", vec![Value::Integer(bound.into())]);
                    let Value::Integer(n) = value else { panic!("Random gave {value:?}") };
                    assert!((1..=i64::from(bound)).contains(&n));
                    n
                }).collect::<Vec<_>>()
            };
            prop_assert_eq!(draw(), draw());
            prop_assert!(dispatch_call(None, "Random", vec![Value::Integer(0)], &mut ctx).is_error());
        }

        #[test]
        fn new_guids_round_trip_as_distinct_non_null_v4_values(count in 2..32usize) {
            let mut ctx = ctx();
            let mut seen = BTreeSet::new();
            for _ in 0..count {
                let guid = call(&mut ctx, "CreateGuid", vec![]);
                let Value::Guid(text) = &guid else { panic!("CreateGuid gave {guid:?}") };
                prop_assert!(seen.insert(text.clone()));
                prop_assert_eq!(text.len(), 38);
                prop_assert_eq!(text.as_bytes()[15], b'4');
                prop_assert!(matches!(text.as_bytes()[20], b'8' | b'9' | b'A' | b'B'));
                let null = call(&mut ctx, "IsNullGuid", vec![guid.clone()]);
                prop_assert_eq!(null, Value::Boolean(false));
                let args = vec![Value::default_for("guid").unwrap(), Value::Text(text.clone())];
                prop_assert_eq!(call(&mut ctx, "Evaluate", args), Value::Boolean(true));
                prop_assert_eq!(ctx.var_writebacks.as_slice(), &[(0, guid)]);
            }
        }

        #[test]
        fn utc_clock_stays_independent_of_workdate(workday in 1..=700_000i64) {
            let mut ctx = ctx();
            call(&mut ctx, "WorkDate", vec![Value::Date(workday)]);
            let before = utc_now();
            let mut read = |name| call(&mut ctx, name, vec![]);
            let Value::Date(day) = read("Today") else { panic!("expected Date") };
            let Value::Time(time) = read("Time") else { panic!("expected Time") };
            let Value::DateTime(stamp) = read("CurrentDateTime") else { panic!("expected DateTime") };
            let after = utc_now();
            prop_assert_eq!(read("WorkDate"), Value::Date(workday));
            prop_assert!((before..=after).contains(&stamp));
            let mut days = before / MS_PER_DAY..=after / MS_PER_DAY;
            prop_assert!(days.contains(&day));
            prop_assert!((0..MS_PER_DAY).contains(&time));
            // A sample spanning midnight may have read Time on either day.
            prop_assert!(days.any(|d| (before..=after).contains(&(d * MS_PER_DAY + time))));
        }
    }
}
