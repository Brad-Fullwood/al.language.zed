//! Replays the server results of `tests/fixtures/builtins_server.txt` through
//! the interpreter. Each row is one AL procedure that sets `Res: Text`. A row
//! whose local result differs from the server's must be listed under `differ`
//! in `tests/fixtures/builtins_open.txt`, and a listed row that stops differing
//! fails the test, so that file is the list of open differences. A second test
//! checks that every builtin the dispatch knows has a server row or a
//! `no-server-row` entry in the same file.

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
use crate::interpreter::value::Value;
use crate::test_support::MockSource as Workspace;

const SERVER_ROWS: &str = include_str!("../../tests/fixtures/builtins_server.txt");
const OPEN_ITEMS: &str = include_str!("../../tests/fixtures/builtins_open.txt");

/// The enum the fixture's `Col` local refers to, as the server probe declared it.
const COLOR_ENUM: &str = r#"enum 50170 "Chk Color"
{
    Extensible = false;
    value(0; Red) { Caption = 'Red Cap'; }
    value(1; "Light Blue") { Caption = 'Light Blue Cap'; }
}
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Ok(String),
    Error(String),
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Outcome::Ok(text) => write!(f, "ok {text:?}"),
            Outcome::Error(text) => write!(f, "error {text:?}"),
        }
    }
}

struct Row {
    id: String,
    statements: String,
    server: Outcome,
}

struct Fixture {
    /// `(name, declaration)` of each local, in fixture order.
    locals: Vec<(String, String)>,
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
    let mut locals = Vec::new();
    let mut rows = Vec::new();
    for line in SERVER_ROWS.lines() {
        if let Some(local) = line.strip_prefix("# local ") {
            let name = local.split(':').next().expect("a local name").trim();
            locals.push((name.to_string(), local.to_string()));
            continue;
        }
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let mut fields = line.splitn(3, '\t');
        let id = fields.next().expect("an id").to_string();
        let statements = fields.next().expect("statements").to_string();
        let outcome = fields.next().expect("an outcome");
        let server = if let Some(rest) = outcome.strip_prefix("ok ") {
            Outcome::Ok(parse_json_string(rest).0)
        } else if let Some(rest) = outcome.strip_prefix("error ") {
            Outcome::Error(parse_json_string(rest).0)
        } else {
            panic!("row {id}: unknown outcome {outcome}");
        };
        rows.push(Row {
            id,
            statements,
            server,
        });
    }
    Fixture { locals, rows }
}

/// The `differ` and `no-server-row` entries of `builtins_open.txt`.
struct OpenItems {
    differ: BTreeMap<String, String>,
    no_server_row: BTreeMap<String, String>,
}

fn open_items() -> OpenItems {
    let mut differ = BTreeMap::new();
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
            "no-server-row" => &mut no_server_row,
            other => panic!("unknown entry kind {other}"),
        };
        assert!(target.insert(key.clone(), reason).is_none(), "{key} twice");
    }
    OpenItems {
        differ,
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
        let declared: Vec<&String> = fixture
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
    }
    source.push_str("}\n");
    source
}

fn local_outcomes(fixture: &Fixture) -> Vec<Outcome> {
    let workspace = Arc::new(Workspace::new());
    workspace.file_index.add_file(
        std::path::PathBuf::from("/ws/ChkColor.al"),
        COLOR_ENUM.to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/ws/ChkBuiltinCases.al"),
        cases_codeunit(fixture),
    );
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
                Eval::Error(error) => Outcome::Error(error.message),
                other => Outcome::Error(format!("the procedure ended with {other:?}")),
            }
        })
        .collect()
}

#[test]
fn every_server_row_matches_or_is_listed_as_an_open_difference() {
    let fixture = fixture();
    let open = open_items();
    let ids: BTreeSet<&str> = fixture.rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids.len(), fixture.rows.len(), "fixture ids are unique");
    for id in open.differ.keys() {
        assert!(ids.contains(id.as_str()), "differ entry {id} has no row");
    }
    let mut unlisted = Vec::new();
    let mut stale = Vec::new();
    for (row, local) in fixture.rows.iter().zip(local_outcomes(&fixture)) {
        let same = row.server == local;
        let listed = open.differ.contains_key(&row.id);
        if !same && !listed {
            unlisted.push(format!(
                "{}\n    AL: {}\n    server: {}\n    local:  {}",
                row.id, row.statements, row.server, local
            ));
        }
        if same && listed {
            stale.push(row.id.clone());
        }
    }
    assert!(
        unlisted.is_empty() && stale.is_empty(),
        "{} rows differ from the server and are not listed:\n{}\n{} listed rows match now: {:?}",
        unlisted.len(),
        unlisted.join("\n"),
        stale.len(),
        stale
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
    } else {
        return None;
    };
    Some(family)
}

/// Global builtins AL calls without parentheses.
const NILADIC_BUILTINS: &[&str] = &["today", "time", "workdate", "currentdatetime"];

/// `family.method` for each method call on a fixture local, and
/// `global.name` for each call the statements make outside a method call.
fn covered_names(fixture: &Fixture) -> BTreeSet<String> {
    let families: BTreeMap<String, &str> = fixture
        .locals
        .iter()
        .filter_map(|(name, declaration)| {
            Some((name.to_ascii_lowercase(), local_family(declaration)?))
        })
        .collect();
    let mut covered = BTreeSet::new();
    for row in &fixture.rows {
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
    let covered = covered_names(&fixture);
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
