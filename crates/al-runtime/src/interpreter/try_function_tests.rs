//! `[TryFunction]` calls, each test against a row of checks-A5.md round 4,
//! check D1 (CDX, Business Central 29).

use std::sync::Arc;

use crate::interpreter::dispatch::{dispatch_call, DispatchCtx};
use crate::interpreter::scope::Eval;
use crate::interpreter::value::{Value, UNSUPPORTED_PREFIX};
use crate::test_support::MockSource as Workspace;

const TRY_ROW_TABLE: &str = r#"table 50300 "Try Row"
{
    fields
    {
        field(1; Id; Integer) { }
    }
    keys
    {
        key(PK; Id) { Clustered = true; }
    }

    [TryFunction]
    procedure TryCheck()
    begin
        Error('row check');
    end;
}
"#;

const TRY_OTHER: &str = r#"codeunit 50301 "Try Other"
{
    [TryFunction]
    procedure TryFails()
    begin
        Error('other');
    end;
}
"#;

const TRY_PROBE: &str = r#"codeunit 50302 "Try Probe"
{
    [TryFunction]
    local procedure TryOk()
    begin
    end;

    [TryFunction]
    local procedure TryFail()
    var
        R: Record "Try Row";
    begin
        R.Init();
        R.Id := 100;
        R.Insert();
        Error('boom');
    end;

    [TryFunction]
    local procedure TryFailNoWrite()
    begin
        Error('boom');
    end;

    [TryFunction]
    local procedure TryFailTemp(var T: Record "Try Row" temporary)
    begin
        T.Init();
        T.Id := 200;
        T.Insert();
        Error('boom temp');
    end;

    [TryFunction]
    local procedure TryOuterUsesInner(var InnerResult: Text)
    begin
        InnerResult := Format(TryFailNoWrite());
    end;

    [TryFunction]
    local procedure TryOuterStatementInner()
    begin
        TryFailNoWrite();
    end;

    [TryFunction]
    local procedure TryVar(var X: Integer)
    begin
        X := 5;
        Error('boom var');
    end;

    [TryFunction]
    local procedure TryBlock()
    begin
        if TryOk() then
            exit;
        Error('x');
    end;

    [TryFunction]
    local procedure TryGap()
    var
        Matrix: array[2, 3] of Integer;
        N: Integer;
    begin
        N := ArrayLen(Matrix, 2);
    end;

    procedure Case1(): Text
    begin
        if TryOk() then
            exit('then');
        exit('else');
    end;

    procedure Case2(): Text
    var
        Ok: Boolean;
    begin
        Ok := TryOk();
        exit(Format(Ok) + ' [' + GetLastErrorText() + ']');
    end;

    procedure Case3(): Text
    begin
        if not TryFailNoWrite() then
            exit('then [' + GetLastErrorText() + ']');
        exit('else');
    end;

    procedure Case4(): Text
    var
        Ok: Boolean;
    begin
        Ok := TryFailNoWrite();
        exit(Format(Ok) + ' [' + GetLastErrorText() + ']');
    end;

    procedure Case5(): Text
    var
        R: Record "Try Row";
        Ok: Boolean;
        Before: Integer;
    begin
        Before := R.Count();
        Ok := TryFail();
        exit(Format(Before) + ' ' + Format(Ok) + ' ' + Format(R.Count()));
    end;

    procedure Case6(): Text
    begin
        TryFailNoWrite();
        exit('returned');
    end;

    procedure Case7(): Text
    var
        Ok: Boolean;
        Inner: Text;
    begin
        Ok := TryOuterUsesInner(Inner);
        exit(Format(Ok) + ' ' + Inner);
    end;

    procedure Case8(): Text
    var
        Ok: Boolean;
    begin
        Ok := TryOuterStatementInner();
        exit(Format(Ok) + ' [' + GetLastErrorText() + ']');
    end;

    procedure Case9(): Text
    var
        Ok: Boolean;
        X: Integer;
    begin
        X := 1;
        Ok := TryVar(X);
        exit(Format(Ok) + ' ' + Format(X));
    end;

    procedure Case10(): Text
    var
        Ok: Boolean;
    begin
        Ok := TryBlock();
        exit(Format(Ok));
    end;

    procedure Case11(): Text
    var
        Ok: Boolean;
    begin
        Ok := TryFailNoWrite();
        Ok := TryOk();
        exit(Format(Ok) + ' [' + GetLastErrorText() + ']');
    end;

    procedure Case12(): Text
    var
        T: Record "Try Row" temporary;
        Ok: Boolean;
    begin
        Ok := TryFailTemp(T);
        exit(Format(Ok) + ' ' + Format(T.Count()));
    end;

    procedure Case13(): Text
    begin
        TryOk();
        exit('returned');
    end;

    procedure Case15(): Text
    begin
        asserterror TryBlock();
        exit('passed');
    end;

    procedure ShapeExit(): Boolean
    begin
        exit(TryFailNoWrite());
    end;

    procedure ShapeArgument(): Text
    begin
        exit(Format(TryFailNoWrite()));
    end;

    procedure ShapeCodeunitVariable(): Text
    var
        Other: Codeunit "Try Other";
    begin
        if not Other.TryFails() then
            exit('caught [' + GetLastErrorText() + ']');
        exit('not caught');
    end;

    procedure ShapeTableProcedure(): Text
    var
        R: Record "Try Row";
    begin
        if not R.TryCheck() then
            exit('caught [' + GetLastErrorText() + ']');
        exit('not caught');
    end;

    procedure StatementCodeunitVariable(): Text
    var
        Other: Codeunit "Try Other";
    begin
        Other.TryFails();
        exit('not raised');
    end;

    procedure StatementTableProcedure(): Text
    var
        R: Record "Try Row";
    begin
        R.TryCheck();
        exit('not raised');
    end;

    procedure ShapeGap(): Text
    begin
        if not TryGap() then
            exit('caught');
        exit('not caught');
    end;
}
"#;

fn run_probe(proc: &str) -> Eval {
    let ws = Arc::new(Workspace::new());
    for (path, src) in [
        ("/ws/TryRow.al", TRY_ROW_TABLE),
        ("/ws/TryOther.al", TRY_OTHER),
        ("/ws/TryProbe.al", TRY_PROBE),
    ] {
        ws.file_index
            .add_file(std::path::PathBuf::from(path), src.to_string());
    }
    let mut ctx = DispatchCtx::new_with_records(ws, Default::default());
    dispatch_call(Some("Try Probe"), proc, vec![], &mut ctx)
}

fn text_of(proc: &str) -> String {
    match run_probe(proc) {
        Eval::Normal(Value::Text(t)) | Eval::Exit(Value::Text(t)) => t,
        Eval::Normal(Value::Boolean(b)) | Eval::Exit(Value::Boolean(b)) => format!("bool {b}"),
        Eval::Error(e) => format!("error: {}", e.message),
        other => format!("{other:?}"),
    }
}

/// Each D1 row: the case procedure and the result BC gave.
#[test]
fn a_try_method_call_returns_what_bc_returns() {
    let cases = [
        ("Case1", "then"),        // D1-1
        ("Case2", "Yes []"),      // D1-2
        ("Case3", "then [boom]"), // D1-3
        ("Case4", "No [boom]"),   // D1-4
        ("Case5", "0 No 1"),      // D1-5: the insert is kept
        ("Case6", "error: boom"), // D1-6: a statement lets the error through
        ("Case7", "Yes No"),      // D1-7
        ("Case8", "No [boom]"),   // D1-8
        ("Case9", "No 5"),        // D1-9: the var value stays
        ("Case10", "Yes"),        // D1-10
        ("Case11", "Yes [boom]"), // D1-11: success keeps the last error
        ("Case12", "No 1"),       // D1-12
        ("Case13", "returned"),   // D1-13
    ];
    let mut wrong = Vec::new();
    for (proc, expected) in cases {
        let got = text_of(proc);
        if got != expected {
            wrong.push(format!("{proc}: expected {expected}, got {got}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// D1-15: `asserterror` around a try method that raises nothing fails.
#[test]
fn asserterror_around_a_try_method_that_succeeds_fails() {
    assert!(
        matches!(run_probe("Case15"), Eval::Error(_)),
        "asserterror must report that no error was raised"
    );
}

/// The other places a call's value is used, read as D1-3 reads them.
#[test]
fn every_call_shape_of_a_try_method_follows_its_position() {
    let cases = [
        ("ShapeExit", "bool false"),
        ("ShapeArgument", "No"),
        ("ShapeCodeunitVariable", "caught [other]"),
        ("ShapeTableProcedure", "caught [row check]"),
    ];
    let mut wrong = Vec::new();
    for (proc, expected) in cases {
        let got = text_of(proc);
        if got != expected {
            wrong.push(format!("{proc}: expected {expected}, got {got}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A try method called as a statement lets its error reach the caller on
/// every receiver, as D1-6 does for a procedure of the same object and S1-6 of
/// checks-A5.md round 5 for a codeunit variable.
#[test]
fn a_try_method_called_as_a_statement_raises_on_every_receiver() {
    let cases = [
        ("Case6", "error: boom"),
        ("StatementCodeunitVariable", "error: other"),
        ("StatementTableProcedure", "error: row check"),
    ];
    let mut wrong = Vec::new();
    for (proc, expected) in cases {
        let got = text_of(proc);
        if got != expected {
            wrong.push(format!("{proc}: expected {expected}, got {got}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A try method does not catch AL the local runtime does not implement.
#[test]
fn a_try_method_does_not_catch_a_local_runtime_gap() {
    match run_probe("ShapeGap") {
        Eval::Error(e) => assert!(e.message.starts_with(UNSUPPORTED_PREFIX), "{}", e.message),
        other => panic!("expected the gap error, got {other:?}"),
    }
}

const ARG_HELPER: &str = r#"codeunit 50303 "Arg Helper"
{
    [TryFunction]
    procedure TryNoop(X: Integer)
    begin
    end;

    procedure Fails(): Integer
    var
        R: Record "Try Row";
    begin
        R.Init();
        R.Id := 300;
        R.Insert();
        Error('arg boom');
    end;
}
"#;

const ARG_PROBE: &str = r#"codeunit 50304 "Arg Probe"
{
    var
        G: Integer;

    [TryFunction]
    local procedure TryNoop(X: Integer)
    begin
    end;

    [TryFunction]
    local procedure TryNoop2(A: Integer; B: Integer)
    begin
    end;

    local procedure Fails(): Integer
    var
        R: Record "Try Row";
    begin
        R.Init();
        R.Id := 300;
        R.Insert();
        Error('arg boom');
    end;

    local procedure SetG(): Integer
    begin
        G := 5;
        exit(0);
    end;

    local procedure Rows(): Text
    var
        R: Record "Try Row";
    begin
        exit(Format(R.Count()));
    end;

    procedure S1(): Text
    begin
        if not TryNoop(Fails()) then
            exit('then [' + GetLastErrorText() + '] rows=' + Rows());
        exit('else');
    end;

    procedure S2(): Text
    var
        Ok: Boolean;
    begin
        Ok := TryNoop(Fails());
        exit(Format(Ok) + ' [' + GetLastErrorText() + '] rows=' + Rows());
    end;

    procedure S3(): Text
    begin
        TryNoop(Fails());
        exit('not raised');
    end;

    procedure S4(): Text
    var
        Cu: Codeunit "Arg Helper";
    begin
        if not Cu.TryNoop(Cu.Fails()) then
            exit('then [' + GetLastErrorText() + '] rows=' + Rows());
        exit('else');
    end;

    procedure S5(): Text
    var
        Cu: Codeunit "Arg Helper";
        Ok: Boolean;
    begin
        Ok := Cu.TryNoop(Cu.Fails());
        exit(Format(Ok) + ' [' + GetLastErrorText() + '] rows=' + Rows());
    end;

    procedure S6(): Text
    var
        Cu: Codeunit "Arg Helper";
    begin
        Cu.TryNoop(Cu.Fails());
        exit('not raised');
    end;

    procedure S7(): Text
    var
        Ok: Boolean;
    begin
        Ok := TryNoop2(SetG(), Fails());
        exit(Format(Ok) + ' G=' + Format(G) + ' [' + GetLastErrorText() + ']');
    end;

    procedure S8(): Text
    begin
        if not TryNoop2(SetG(), Fails()) then
            exit('then G=' + Format(G) + ' [' + GetLastErrorText() + ']');
        exit('else');
    end;
}
"#;

fn run_arg_probe(proc: &str) -> String {
    let ws = Arc::new(Workspace::new());
    for (path, src) in [
        ("/ws/TryRow.al", TRY_ROW_TABLE),
        ("/ws/ArgHelper.al", ARG_HELPER),
        ("/ws/ArgProbe.al", ARG_PROBE),
    ] {
        ws.file_index
            .add_file(std::path::PathBuf::from(path), src.to_string());
    }
    let mut ctx = DispatchCtx::new_with_records(ws, Default::default());
    match dispatch_call(Some("Arg Probe"), proc, vec![], &mut ctx) {
        Eval::Normal(Value::Text(t)) | Eval::Exit(Value::Text(t)) => t,
        Eval::Error(e) => format!("error: {}", e.message),
        other => format!("{other:?}"),
    }
}

/// An error in the arguments of a try method call, against S1 of
/// checks-A5.md round 5: caught where the value is used, with the row the
/// argument inserted and the global it set kept, and raised as a statement.
#[test]
fn a_try_method_catches_an_error_in_its_arguments_where_its_value_is_used() {
    let cases = [
        ("S1", "then [arg boom] rows=1"), // S1-1
        ("S2", "No [arg boom] rows=1"),   // S1-2
        ("S3", "error: arg boom"),        // S1-3
        ("S4", "then [arg boom] rows=1"), // S1-4
        ("S5", "No [arg boom] rows=1"),   // S1-5
        ("S6", "error: arg boom"),        // S1-6
        ("S7", "No G=5 [arg boom]"),      // S1-7
        ("S8", "then G=5 [arg boom]"),    // S1-8
    ];
    let mut wrong = Vec::new();
    for (proc, expected) in cases {
        let got = run_arg_probe(proc);
        if got != expected {
            wrong.push(format!("{proc}: expected {expected}, got {got}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
