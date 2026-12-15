//! Calls without an argument list. The expected meanings are what `alc`
//! 18.0.43 compiles: a variable, then a procedure, then a field, then a
//! record method or builtin.

use std::sync::Arc;

use crate::interpreter::dispatch::{dispatch_call, DispatchCtx};
use crate::interpreter::scope::Eval;
use crate::interpreter::value::Value;
use crate::test_support::MockSource as Workspace;

const PROBE: &str = r#"codeunit 50320 "Implicit Call Probe"
{
    var
        Log: Text;
        Depth: Integer;

    local procedure GetValue(): Integer
    begin
        exit(42);
    end;

    local procedure GetValue(Add: Integer): Integer
    begin
        exit(42 + Add);
    end;

    local procedure SaveLog()
    begin
        Log += 'saved';
    end;

    local procedure FailFast()
    begin
        Error('Executed helper');
    end;

    local procedure Today(): Text
    begin
        exit('own');
    end;

    local procedure UpperCase(Value: Text): Text
    begin
        exit('own ' + Value);
    end;

    local procedure CountDown(): Integer
    begin
        Depth += 1;
        if Depth < 3 then
            exit(CountDown);
        exit(Depth);
    end;

    [TryFunction]
    local procedure TryFail()
    begin
        Error('caught');
    end;

    procedure Statement(): Text
    begin
        SaveLog;
        exit(Log);
    end;

    procedure Expression(): Text
    begin
        if GetValue <> 42 then
            Error('Wrong answer');
        exit(Format(GetValue + 1));
    end;

    procedure Argument(): Text
    begin
        exit(Format(GetValue(GetValue)));
    end;

    procedure LocalVariable(): Text
    var
        GetValue: Integer;
    begin
        GetValue := 7;
        exit(Format(GetValue));
    end;

    procedure OwnBeforeBuiltin(): Text
    begin
        exit(Today + ' ' + Today() + ' ' + UpperCase('a'));
    end;

    procedure OwnMember(): Text
    begin
        this.SaveLog;
        exit(Log + Format(this.GetValue()) + Format(this.GetValue));
    end;

    procedure Recursive(): Text
    begin
        exit(Format(CountDown));
    end;

    procedure TryResult(): Text
    begin
        if TryFail then
            exit('true');
        exit(GetLastErrorText);
    end;

    procedure Qualified(): Text
    var
        Helper: Codeunit "Implicit Call Helper";
    begin
        Helper.Add;
        Helper.Add;
        exit(Format(Helper.Total));
    end;

    procedure TableCode(): Text
    var
        Row: Record "Implicit Call Row";
    begin
        Row.Id := 1;
        Row.Insert(true);
        Row.Get(1);
        exit(Row.Note + ' ' + Row.Both);
    end;

    procedure Fails(): Text
    begin
        FailFast;
        exit('not reached');
    end;
}
"#;

const HELPER: &str = r#"codeunit 50321 "Implicit Call Helper"
{
    var
        Sum: Integer;

    procedure Add()
    begin
        Sum += 1;
    end;

    procedure Total(): Integer
    begin
        exit(Sum);
    end;
}
"#;

const ROW: &str = r#"table 50322 "Implicit Call Row"
{
    fields
    {
        field(1; Id; Integer) { }
        field(2; Note; Text[50]) { }
        field(3; Both; Text[50]) { }
    }
    keys
    {
        key(PK; Id) { }
    }

    trigger OnInsert()
    begin
        SetNote;
    end;

    local procedure SetNote()
    begin
        Note := Both;
    end;

    procedure Both(): Text
    begin
        if Count = 0 then
            exit('procedure');
        exit('one row');
    end;
}
"#;

fn run(procedure: &str) -> Eval {
    let workspace = Workspace::new();
    for (path, source) in [
        ("/tmp/Probe.Codeunit.al", PROBE),
        ("/tmp/Helper.Codeunit.al", HELPER),
        ("/tmp/Row.Table.al", ROW),
    ] {
        workspace
            .file_index
            .add_file(std::path::PathBuf::from(path), source.to_string());
    }
    let mut ctx = DispatchCtx::new_with_records(Arc::new(workspace), Default::default());
    dispatch_call(Some("Implicit Call Probe"), procedure, vec![], &mut ctx)
}

#[test]
fn a_name_without_an_argument_list_is_a_call() {
    let mut wrong = Vec::new();
    for (procedure, expected) in [
        ("Statement", "saved"),
        ("Expression", "43"),
        ("Argument", "84"),
        ("LocalVariable", "7"),
        ("OwnBeforeBuiltin", "own own own a"),
        ("OwnMember", "saved4242"),
        ("Recursive", "3"),
        ("TryResult", "caught"),
        ("Qualified", "2"),
        ("TableCode", "procedure one row"),
    ] {
        let got = match run(procedure) {
            Eval::Normal(Value::Text(text)) | Eval::Exit(Value::Text(text)) => text,
            other => format!("{other:?}"),
        };
        if got != expected {
            wrong.push(format!("{procedure}: expected {expected}, got {got}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn an_error_in_a_procedure_called_without_an_argument_list_reaches_the_caller() {
    match run("Fails") {
        Eval::Error(error) => assert_eq!(error.message, "Executed helper"),
        other => panic!("expected the error of the helper, got {other:?}"),
    }
}
