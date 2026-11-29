//! Methods with an optional Boolean result, as a statement and with the
//! result used. Each case is a row of checks-A5.md round 4, check D2 (CDX,
//! Business Central 29): starting state `D` = a:1, `L` = 10, 20, `JO` = a:1,
//! `JA` = [1], `V` = 7.

use std::sync::Arc;

use crate::interpreter::dispatch::{dispatch_call, DispatchCtx};
use crate::interpreter::scope::Eval;
use crate::interpreter::value::Value;
use crate::test_support::MockSource as Workspace;

const PROBE: &str = r#"codeunit 50310 "Optional Result Probe"
{
    procedure Case1(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        D.Get('missing', V);
        exit('V=' + Format(V));
    end;

    procedure Case2(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        Ok := D.Get('missing', V);
        exit(Format(Ok) + ' V=' + Format(V));
    end;

    procedure Case3(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        V := D.Get('missing');
        exit('V=' + Format(V));
    end;

    procedure Case4(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        L.Remove(99);
        exit('count=' + Format(L.Count()));
    end;

    procedure Case5(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        Ok := L.Remove(99);
        exit(Format(Ok));
    end;

    procedure Case6(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        L.Get(9, V);
        exit('V=' + Format(V));
    end;

    procedure Case7(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        Ok := L.Get(9, V);
        exit(Format(Ok) + ' V=' + Format(V));
    end;

    procedure Case8(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        L.Set(9, 1);
        exit('count=' + Format(L.Count()));
    end;

    procedure Case9(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        L.Set(9, 1, V);
        exit('V=' + Format(V));
    end;

    procedure Case10(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        Ok := L.Set(9, 1, V);
        exit(Format(Ok) + ' V=' + Format(V));
    end;

    procedure Case11(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        L.Insert(9, 1);
        exit('count=' + Format(L.Count()));
    end;

    procedure Case12(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        L.RemoveAt(9);
        exit('count=' + Format(L.Count()));
    end;

    procedure Case13(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        L.RemoveRange(2, 5);
        exit('count=' + Format(L.Count()));
    end;

    procedure Case14(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        Ok := L.RemoveRange(2, 5);
        exit(Format(Ok) + ' count=' + Format(L.Count()));
    end;

    procedure Case15(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        D.Add('a', 2);
        exit('count=' + Format(D.Count()));
    end;

    procedure Case16(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        D.Remove('missing');
        exit('count=' + Format(D.Count()));
    end;

    procedure Case17(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        Ok := D.Remove('missing');
        exit(Format(Ok));
    end;

    procedure Case18(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        D.Set('new', 3, V);
        exit('V=' + Format(V) + ' count=' + Format(D.Count()));
    end;

    procedure Case19(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        Ok := D.Set('new', 3, V);
        exit(Format(Ok) + ' V=' + Format(V));
    end;

    procedure Case20(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        JO.Get('missing', Tok);
        exit('done');
    end;

    procedure Case21(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        Ok := JO.Get('missing', Tok);
        exit(Format(Ok));
    end;

    procedure Case22(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        JO.SelectToken('$.missing', Tok);
        exit('done');
    end;

    procedure Case23(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        Ok := JO.SelectToken('$.missing', Tok);
        exit(Format(Ok));
    end;

    procedure Case24(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        JO.Add('a', 2);
        exit('done');
    end;

    procedure Case25(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        Ok := JO.Add('a', 2);
        exit(Format(Ok));
    end;

    procedure Case26(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        JA.Get(9, Tok);
        exit('done');
    end;

    procedure Case27(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        Ok := JA.Get(9, Tok);
        exit(Format(Ok));
    end;

    procedure Case28(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        if D.Get('missing', V) then exit('then V=' + Format(V));
        exit('else V=' + Format(V));
    end;

    procedure Case29(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        D.Get('a', V);
        exit('V=' + Format(V));
    end;

    procedure Case30(): Text
    var
        D: Dictionary of [Text, Integer];
        L: List of [Integer];
        JO: JsonObject;
        JA: JsonArray;
        Tok: JsonToken;
        V: Integer;
        Ok: Boolean;
    begin
        D.Add('a', 1);
        L.Add(10);
        L.Add(20);
        JO.Add('a', 1);
        JA.Add(1);
        V := 7;
        JO.Remove('missing');
        exit('done');
    end;
}
"#;

fn run_case(case_no: i32) -> Eval {
    let ws = Arc::new(Workspace::new());
    ws.file_index
        .add_file(std::path::PathBuf::from("/ws/Probe.al"), PROBE.to_string());
    let mut ctx = DispatchCtx::new_with_records(ws, Default::default());
    dispatch_call(
        Some("Optional Result Probe"),
        &format!("Case{case_no}"),
        vec![],
        &mut ctx,
    )
}

/// D2-1 to D2-30: "error" where BC raised an error, otherwise what the case
/// read afterwards.
#[test]
fn optional_results_raise_only_as_a_statement_as_bc_does() {
    let cases = [
        (1, "error"),
        (2, "No V=7"),
        (3, "error"),
        (4, "count=2"),
        (5, "No"),
        (6, "error"),
        (7, "No V=7"),
        (8, "error"),
        (9, "error"),
        (10, "No V=7"),
        (11, "error"),
        (12, "error"),
        (13, "error"),
        (14, "No count=2"),
        (15, "error"),
        (16, "count=1"),
        (17, "No"),
        (18, "V=7 count=2"),
        (19, "No V=7"),
        (20, "error"),
        (21, "No"),
        (22, "error"),
        (23, "No"),
        (24, "error"),
        (25, "No"),
        (26, "error"),
        (27, "No"),
        (28, "else V=7"),
        (29, "V=1"),
        (30, "done"),
    ];
    let mut wrong = Vec::new();
    for (case_no, expected) in cases {
        let got = match run_case(case_no) {
            Eval::Error(_) => "error".to_string(),
            Eval::Normal(Value::Text(t)) | Eval::Exit(Value::Text(t)) => t,
            other => format!("{other:?}"),
        };
        if got != expected {
            wrong.push(format!("D2-{case_no}: expected {expected}, got {got}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// D2-1 and D2-3: the error text BC gives for a missing Dictionary key.
#[test]
fn a_missing_dictionary_key_gives_the_bc_error_text() {
    for case_no in [1, 3] {
        match run_case(case_no) {
            Eval::Error(e) => assert_eq!(
                e.message, "The given key was not present in the dictionary.",
                "D2-{case_no}"
            ),
            other => panic!("D2-{case_no}: expected an error, got {other:?}"),
        }
    }
}
