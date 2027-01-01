//! End-to-end interpreter tests for workspace procedure dispatch, records,
//! FlowFields, and list values.
//!
//! Each test builds a tiny workspace (`MockSource`) containing real AL table
//! and codeunit objects, then drives a test procedure through `dispatch_call`
//! — the same path the test engine uses. Assertions are on the **returned
//! value** (via `exit(...)`), never just on `Eval::Normal`.

#![cfg(test)]

use std::sync::Arc;

use crate::interpreter::dispatch::{dispatch_call, DispatchCtx};
use crate::interpreter::scope::Eval;
use crate::interpreter::value::Value;
use crate::test_support::MockSource as Workspace;
use rust_decimal_macros::dec;

/// A workspace table with a `Code` primary key and a couple of data fields.
const ITEM_TABLE: &str = r#"table 50100 "Item"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Description; Text[100]) { }
        field(3; "Unit Price"; Decimal) { }
    }
    keys
    {
        key(PK; "No.") { Clustered = true; }
    }
}
"#;

/// A workspace table with an Integer primary key (clean for range filters).
const NUM_TABLE: &str = r#"table 50102 "Num"
{
    fields
    {
        field(1; "Entry No."; Integer) { }
        field(2; Amount; Decimal) { }
    }
    keys
    {
        key(PK; "Entry No.") { }
    }
}
"#;

fn run(files: &[(&str, &str)], object: &str, proc: &str, args: Vec<Value>) -> Eval {
    let ws = Arc::new(Workspace::new());
    for (path, src) in files {
        ws.file_index
            .add_file(std::path::PathBuf::from(path), src.to_string());
    }
    let mut ctx = DispatchCtx::new_with_records(ws, Default::default());
    let result = dispatch_call(Some(object), proc, args, &mut ctx);
    ctx.finish_test(result)
}

fn ok(eval: Eval) -> Value {
    match eval {
        Eval::Normal(v) | Eval::Exit(v) => v,
        Eval::Error(e) => panic!("unexpected error: {}", e.message),
        Eval::Break | Eval::Continue => panic!("unexpected break/continue"),
    }
}

fn error_message(eval: Eval) -> String {
    match eval {
        Eval::Error(error) => error.message,
        other => panic!("expected an interpreter error, got {other:?}"),
    }
}

#[test]
fn var_param_mutation_propagates_to_caller() {
    let cu = r#"codeunit 50190 "VarParam Tests"
{
    procedure Bump(var n: Integer)
    begin
        n := n + 1;
    end;

    procedure Run(): Integer
    var
        x: Integer;
    begin
        x := 10;
        Bump(x);
        exit(x);
    end;
}
"#;
    let r = run(&[("/ws/VarParam.al", cu)], "VarParam Tests", "Run", vec![]);
    assert_eq!(ok(r), Value::Integer(11));
}

#[test]
fn same_codeunit_nested_call_preserves_object_globals() {
    let cu = r#"codeunit 50189 "Global State Tests"
{
    var
        Counter: Integer;

    procedure Run(): Integer
    begin
        Increment();
        Increment();
        exit(Counter);
    end;

    local procedure Increment()
    begin
        Counter := Counter + 1;
    end;
}
"#;
    let result = run(
        &[("/ws/GlobalStateTests.al", cu)],
        "Global State Tests",
        "Run",
        vec![],
    );
    assert_eq!(ok(result), Value::Integer(2));
}

/// A codeunit with globals called through a variable failed closed
/// ("stateful codeunit requires live BC"): each variable is an instance
/// whose globals persist between its calls, as in BC.
#[test]
fn codeunit_variables_keep_their_own_globals() {
    let stateful = r#"codeunit 50187 "Stateful Helper"
{
    var
        Counter: Integer;

    procedure Next(): Integer
    begin
        Counter := Counter + 1;
        exit(Counter);
    end;
}
"#;
    let single = r#"codeunit 50189 "Session Counter"
{
    SingleInstance = true;

    var
        Counter: Integer;

    procedure Next(): Integer
    begin
        Counter += 1;
        exit(Counter);
    end;
}
"#;
    let caller = r#"codeunit 50188 "Stateful Caller"
{
    procedure Run(): Text
    var
        First: Codeunit "Stateful Helper";
        Second: Codeunit "Stateful Helper";
        Copy: Codeunit "Stateful Helper";
        SessionA: Codeunit "Session Counter";
        SessionB: Codeunit "Session Counter";
    begin
        First.Next();
        First.Next();
        Second.Next();
        Copy := First;
        SessionA.Next();
        exit(Format(First.Next()) + Format(Second.Next()) + Format(Copy.Next()) + Format(SessionB.Next()));
    end;
}
"#;
    let result = run(
        &[
            ("/ws/StatefulHelper.al", stateful),
            ("/ws/SessionCounter.al", single),
            ("/ws/StatefulCaller.al", caller),
        ],
        "Stateful Caller",
        "Run",
        vec![],
    );
    // First: 3; Second: 2; Copy shares First: 4; the SingleInstance
    // codeunit is one instance whichever variable calls it: 2.
    assert_eq!(ok(result), Value::Text("3242".into()));
}

/// A label is a constant, so a helper codeunit whose only globals are labels
/// runs from another codeunit with its labels bound.
#[test]
fn label_only_helper_codeunit_runs_from_another_codeunit() {
    let helper = r#"codeunit 50183 "Label Helper"
{
    var
        HelloLbl: Label 'Hello %1';

    procedure Hello(Name: Text): Text
    begin
        exit(StrSubstNo(HelloLbl, Name));
    end;
}
"#;
    let caller = r#"codeunit 50184 "Label Caller"
{
    procedure Run(): Text
    var
        Helper: Codeunit "Label Helper";
    begin
        exit(Helper.Hello('Ann'));
    end;
}
"#;
    let result = run(
        &[
            ("/ws/LabelHelper.al", helper),
            ("/ws/LabelCaller.al", caller),
        ],
        "Label Caller",
        "Run",
        vec![],
    );
    assert_eq!(ok(result), Value::Text("Hello Ann".into()));
}

#[test]
fn unqualified_call_resolves_only_within_current_object() {
    let caller = r#"codeunit 50185 "Scoped Caller"
{
    procedure Run(): Integer
    begin
        exit(Value());
    end;

    local procedure Value(): Integer
    begin
        exit(1);
    end;
}
"#;
    let collision = r#"codeunit 50186 "Scoped Collision"
{
    procedure Value(): Integer
    begin
        exit(99);
    end;
}
"#;
    let result = run(
        &[
            ("/ws/ScopedCollision.al", collision),
            ("/ws/ScopedCaller.al", caller),
        ],
        "Scoped Caller",
        "Run",
        vec![],
    );
    assert_eq!(ok(result), Value::Integer(1));
}

#[test]
fn decimal_arithmetic_is_exact_end_to_end() {
    let cu = r#"codeunit 50191 "Decimal Tests"
{
    procedure SumIsExact(): Boolean
    var
        d: Decimal;
    begin
        d := 0.1 + 0.2;
        exit(d = 0.3);
    end;

    procedure Accumulate(): Decimal
    var
        total: Decimal;
        i: Integer;
    begin
        total := 0;
        for i := 1 to 10 do
            total := total + 0.1;
        exit(total);
    end;
}
"#;
    let r = run(
        &[("/ws/Decimal.al", cu)],
        "Decimal Tests",
        "SumIsExact",
        vec![],
    );
    assert_eq!(
        ok(r),
        Value::Boolean(true),
        "0.1 + 0.2 must equal 0.3 exactly through the interpreter"
    );

    let r = run(
        &[("/ws/Decimal.al", cu)],
        "Decimal Tests",
        "Accumulate",
        vec![],
    );
    assert_eq!(ok(r), Value::Decimal(dec!(1.0)));
}

#[test]
fn value_param_does_not_propagate() {
    let cu = r#"codeunit 50191 "ByVal Tests"
{
    procedure Bump(n: Integer)
    begin
        n := n + 1;
    end;

    procedure Run(): Integer
    var
        x: Integer;
    begin
        x := 10;
        Bump(x);
        exit(x);
    end;
}
"#;
    let r = run(&[("/ws/ByVal.al", cu)], "ByVal Tests", "Run", vec![]);
    assert_eq!(ok(r), Value::Integer(10));
}

/// alc refuses a literal in a `var` position (AL0130, "A 'var' argument must
/// be an assignable variable"). The runtime has no place to write the value
/// back and reports it. It dropped the value and returned 15.
#[test]
fn a_literal_passed_to_a_var_parameter_is_an_error() {
    let cu = r#"codeunit 50192 "VarLit Tests"
{
    procedure Bump(var n: Integer): Integer
    begin
        n := n + 5;
        exit(n);
    end;

    procedure Run(): Integer
    begin
        exit(Bump(10));
    end;
}
"#;
    let r = run(&[("/ws/VarLit.al", cu)], "VarLit Tests", "Run", vec![]);
    let message = error_message(r);
    assert!(message.contains("'10'"), "{message}");
}

#[test]
fn code_equality_is_case_insensitive() {
    let cu = r#"codeunit 50193 "Code Eq"
{
    procedure Run(): Boolean
    var
        c: Code[10];
    begin
        c := 'abc';
        exit(c = 'ABC');
    end;
}
"#;
    let r = run(&[("/ws/CodeEq.al", cu)], "Code Eq", "Run", vec![]);
    assert_eq!(ok(r), Value::Boolean(true));
}

#[test]
fn text_equality_is_case_sensitive() {
    let cu = r#"codeunit 50194 "Text Eq"
{
    procedure Run(): Boolean
    var
        t: Text;
    begin
        t := 'abc';
        exit(t = 'ABC');
    end;
}
"#;
    let r = run(&[("/ws/TextEq.al", cu)], "Text Eq", "Run", vec![]);
    assert_eq!(ok(r), Value::Boolean(false));
}

#[test]
fn code_case_matching_is_case_insensitive() {
    let cu = r#"codeunit 50195 "Code Case"
{
    procedure Run(): Integer
    var
        c: Code[10];
        r: Integer;
    begin
        c := 'abc';
        case c of
            'ABC':
                r := 5;
            else
                r := 1;
        end;
        exit(r);
    end;
}
"#;
    let r = run(&[("/ws/CodeCase.al", cu)], "Code Case", "Run", vec![]);
    assert_eq!(ok(r), Value::Integer(5));
}

#[test]
fn init_set_insert_get_field_get() {
    let cu = r#"codeunit 50101 "Item Tests"
{
    procedure InsertAndGet(): Text
    var
        Item: Record "Item";
    begin
        Item.Init();
        Item."No." := '1000';
        Item.Description := 'Bike';
        Item.Insert();
        Item.Get('1000');
        exit(Item.Description);
    end;
}
"#;
    let r = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/ItemTests.al", cu)],
        "Item Tests",
        "InsertAndGet",
        vec![],
    );
    assert_eq!(ok(r), Value::Text("Bike".into()));
}

#[test]
fn get_missing_returns_false() {
    let cu = r#"codeunit 50101 "Item Tests"
{
    procedure GetMissing(): Boolean
    var
        Item: Record "Item";
    begin
        exit(Item.Get('NOPE'));
    end;
}
"#;
    let r = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/ItemTests.al", cu)],
        "Item Tests",
        "GetMissing",
        vec![],
    );
    assert_eq!(ok(r), Value::Boolean(false));
}

#[test]
fn field_assignment_then_readback() {
    let cu = r#"codeunit 50101 "Item Tests"
{
    procedure SetThenRead(): Decimal
    var
        Item: Record "Item";
    begin
        Item.Init();
        Item."No." := 'A';
        Item."Unit Price" := 19;
        Item.Insert();
        Item.Get('A');
        exit(Item."Unit Price");
    end;
}
"#;
    let r = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/ItemTests.al", cu)],
        "Item Tests",
        "SetThenRead",
        vec![],
    );
    assert_eq!(
        ok(r),
        Value::Decimal(dec!(19)),
        "an Integer literal stored into a Decimal field reads back as Decimal"
    );
}

#[test]
fn insert_duplicate_key_errors() {
    let cu = r#"codeunit 50101 "Item Tests"
{
    procedure DupInsert()
    var
        Item: Record "Item";
    begin
        Item.Init();
        Item."No." := '1';
        Item.Insert();
        Item.Init();
        Item."No." := '1';
        Item.Insert();
    end;
}
"#;
    let r = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/ItemTests.al", cu)],
        "Item Tests",
        "DupInsert",
        vec![],
    );
    match r {
        Eval::Error(e) => assert_eq!(
            (e.message.as_str(), e.code.as_deref()),
            (
                "The record in table Item already exists. Identification fields and values: No.='1'",
                Some("DB:RecordExists")
            )
        ),
        other => panic!("expected Error, got {other:?}"),
    }
}

/// BC returns 3 for `ArrayLen(Matrix, 2)`, so this asserterror fails the test on
/// BC. The local runtime does not bind an array of two dimensions. Its error must
/// pass through asserterror, or the test would pass locally.
#[test]
fn asserterror_lets_an_unimplemented_arraylen_through() {
    let cu = r#"codeunit 50101 "Gap Tests"
{
    procedure ArrayLenGap()
    var
        Matrix: array[2, 3] of Integer;
        N: Integer;
    begin
        asserterror N := ArrayLen(Matrix, 2);
    end;
}
"#;
    let message = error_message(run(
        &[("/ws/GapTests.al", cu)],
        "Gap Tests",
        "ArrayLenGap",
        vec![],
    ));
    assert!(
        message.starts_with(crate::interpreter::value::UNSUPPORTED_PREFIX),
        "{message}"
    );
}

#[test]
fn asserterror_catches_duplicate_insert() {
    let cu = r#"codeunit 50101 "Item Tests"
{
    procedure DupCaught(): Integer
    var
        Item: Record "Item";
    begin
        Item.Init();
        Item."No." := '1';
        Item.Insert();
        Item.Init();
        Item."No." := '1';
        asserterror Item.Insert();
        exit(42);
    end;
}
"#;
    let r = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/ItemTests.al", cu)],
        "Item Tests",
        "DupCaught",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(42));
}

/// A table with one text key, for the asserterror rollback tests.
const PROBE_TABLE: &str = r#"table 50500 "Probe Row"
{
    fields
    {
        field(1; "Code"; Code[20]) { }
    }
    keys
    {
        key(PK; "Code") { Clustered = true; }
    }
}
"#;

#[test]
fn asserterror_rolls_back_record_writes() {
    let cu = r#"codeunit 50501 "Rollback Tests"
{
    procedure RolledBack(): Integer
    var
        R: Record "Probe Row";
    begin
        R.DeleteAll();
        R."Code" := 'BEFORE';
        R.Insert();
        asserterror InsertAndFail();
        if R.Count() <> 0 then
            exit(1);
        if R.Get('BEFORE') then
            exit(2);
        if GetLastErrorText() <> 'x' then
            exit(3);
        exit(0);
    end;

    local procedure InsertAndFail()
    var
        R2: Record "Probe Row";
    begin
        R2."Code" := 'INSIDE';
        R2.Insert();
        Error('x');
    end;
}
"#;
    let r = run(
        &[("/ws/Probe.al", PROBE_TABLE), ("/ws/RollbackTests.al", cu)],
        "Rollback Tests",
        "RolledBack",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(0));
}

#[test]
fn asserterror_keeps_temporary_record_rows() {
    let cu = r#"codeunit 50502 "Temp Rollback Tests"
{
    procedure TempKept(): Integer
    var
        R: Record "Probe Row" temporary;
    begin
        R."Code" := 'BEFORE';
        R.Insert();
        asserterror InsertAndFail(R);
        if R.Count() = 0 then
            exit(1);
        if not R.Get('BEFORE') then
            exit(2);
        exit(0);
    end;

    local procedure InsertAndFail(var R2: Record "Probe Row" temporary)
    begin
        R2."Code" := 'INSIDE';
        R2.Insert();
        Error('x');
    end;
}
"#;
    let r = run(
        &[
            ("/ws/Probe.al", PROBE_TABLE),
            ("/ws/TempRollbackTests.al", cu),
        ],
        "Temp Rollback Tests",
        "TempKept",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(0));
}

#[test]
fn setrange_then_count() {
    let cu = r#"codeunit 50103 "Num Tests"
{
    procedure CountInRange(): Integer
    var
        Num: Record "Num";
        i: Integer;
    begin
        for i := 1 to 10 do begin
            Num.Init();
            Num."Entry No." := i;
            Num.Insert();
        end;
        Num.SetRange("Entry No.", 3, 7);
        exit(Num.Count());
    end;
}
"#;
    let r = run(
        &[("/ws/Num.al", NUM_TABLE), ("/ws/NumTests.al", cu)],
        "Num Tests",
        "CountInRange",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(5)); // 3,4,5,6,7
}

#[test]
fn setrange_single_value_exact() {
    let cu = r#"codeunit 50103 "Num Tests"
{
    procedure CountExact(): Integer
    var
        Num: Record "Num";
        i: Integer;
    begin
        for i := 1 to 5 do begin
            Num.Init();
            Num."Entry No." := i;
            Num.Insert();
        end;
        Num.SetRange("Entry No.", 4);
        exit(Num.Count());
    end;
}
"#;
    let r = run(
        &[("/ws/Num.al", NUM_TABLE), ("/ws/NumTests.al", cu)],
        "Num Tests",
        "CountExact",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(1));
}

#[test]
fn setfilter_then_count() {
    let cu = r#"codeunit 50103 "Num Tests"
{
    procedure CountFiltered(): Integer
    var
        Num: Record "Num";
        i: Integer;
    begin
        for i := 1 to 6 do begin
            Num.Init();
            Num."Entry No." := i;
            Num.Insert();
        end;
        Num.SetFilter("Entry No.", '>=4');
        exit(Num.Count());
    end;
}
"#;
    let r = run(
        &[("/ws/Num.al", NUM_TABLE), ("/ws/NumTests.al", cu)],
        "Num Tests",
        "CountFiltered",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(3)); // 4,5,6
}

#[test]
fn findset_next_iteration_sums_amount() {
    let cu = r#"codeunit 50103 "Num Tests"
{
    procedure SumAmounts(): Decimal
    var
        Num: Record "Num";
        i: Integer;
        total: Decimal;
    begin
        for i := 1 to 4 do begin
            Num.Init();
            Num."Entry No." := i;
            Num.Amount := i * 10;
            Num.Insert();
        end;
        total := 0;
        if Num.FindSet() then
            repeat
                total := total + Num.Amount;
            until Num.Next() = 0;
        exit(total);
    end;
}
"#;
    let r = run(
        &[("/ws/Num.al", NUM_TABLE), ("/ws/NumTests.al", cu)],
        "Num Tests",
        "SumAmounts",
        vec![],
    );
    assert_eq!(ok(r), Value::Decimal(dec!(100)));
}

#[test]
fn findfirst_reads_lowest_key() {
    let cu = r#"codeunit 50103 "Num Tests"
{
    procedure FirstKey(): Integer
    var
        Num: Record "Num";
    begin
        Num.Init(); Num."Entry No." := 30; Num.Insert();
        Num.Init(); Num."Entry No." := 10; Num.Insert();
        Num.Init(); Num."Entry No." := 20; Num.Insert();
        if Num.FindFirst() then
            exit(Num."Entry No.");
        exit(-1);
    end;
}
"#;
    let r = run(
        &[("/ws/Num.al", NUM_TABLE), ("/ws/NumTests.al", cu)],
        "Num Tests",
        "FirstKey",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(10));
}

#[test]
fn isempty_true_then_false() {
    let cu = r#"codeunit 50103 "Num Tests"
{
    procedure EmptyThenNot(): Boolean
    var
        Num: Record "Num";
        wasEmpty: Boolean;
    begin
        wasEmpty := Num.IsEmpty();
        Num.Init(); Num."Entry No." := 1; Num.Insert();
        exit(wasEmpty and (not Num.IsEmpty()));
    end;
}
"#;
    let r = run(
        &[("/ws/Num.al", NUM_TABLE), ("/ws/NumTests.al", cu)],
        "Num Tests",
        "EmptyThenNot",
        vec![],
    );
    assert_eq!(ok(r), Value::Boolean(true));
}

#[test]
fn delete_then_count() {
    let cu = r#"codeunit 50103 "Num Tests"
{
    procedure DeleteOne(): Integer
    var
        Num: Record "Num";
    begin
        Num.Init(); Num."Entry No." := 1; Num.Insert();
        Num.Init(); Num."Entry No." := 2; Num.Insert();
        Num.Get(1);
        Num.Delete();
        exit(Num.Count());
    end;
}
"#;
    let r = run(
        &[("/ws/Num.al", NUM_TABLE), ("/ws/NumTests.al", cu)],
        "Num Tests",
        "DeleteOne",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(1));
}

#[test]
fn deleteall_empties_table() {
    let cu = r#"codeunit 50103 "Num Tests"
{
    procedure WipeAll(): Integer
    var
        Num: Record "Num";
        i: Integer;
    begin
        for i := 1 to 5 do begin
            Num.Init();
            Num."Entry No." := i;
            Num.Insert();
        end;
        Num.DeleteAll();
        exit(Num.Count());
    end;
}
"#;
    let r = run(
        &[("/ws/Num.al", NUM_TABLE), ("/ws/NumTests.al", cu)],
        "Num Tests",
        "WipeAll",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(0));
}

#[test]
fn modify_updates_row() {
    let cu = r#"codeunit 50101 "Item Tests"
{
    procedure ModifyDesc(): Text
    var
        Item: Record "Item";
    begin
        Item.Init();
        Item."No." := 'X';
        Item.Description := 'Old';
        Item.Insert();
        Item.Get('X');
        Item.Description := 'New';
        Item.Modify();
        Item.Get('X');
        exit(Item.Description);
    end;
}
"#;
    let r = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/ItemTests.al", cu)],
        "Item Tests",
        "ModifyDesc",
        vec![],
    );
    assert_eq!(ok(r), Value::Text("New".into()));
}

#[test]
fn unknown_table_errors_gracefully() {
    let cu = r#"codeunit 50104 "Cust Tests"
{
    procedure UseCustomer()
    var
        Cust: Record "Customer";
    begin
        Cust.Init();
        Cust."No." := '1';
        Cust.Insert();
    end;
}
"#;
    let r = run(
        &[("/ws/CustTests.al", cu)],
        "Cust Tests",
        "UseCustomer",
        vec![],
    );
    match r {
        Eval::Error(e) => assert!(
            e.message.to_lowercase().contains("not found in workspace"),
            "expected a graceful 'not found in workspace' error, got: {}",
            e.message
        ),
        other => panic!("expected Error for unknown table, got {other:?}"),
    }
}

#[test]
fn unknown_table_field_fails_instead_of_getting_a_synthetic_id() {
    let cu = r#"codeunit 50101 "Item Tests"
{
    procedure WriteUnknown()
    var
        Item: Record "Item";
    begin
        Item.Init();
        Item."Not A Field" := 'invented';
    end;
}
"#;
    let result = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/ItemTests.al", cu)],
        "Item Tests",
        "WriteUnknown",
        vec![],
    );
    let message = error_message(result);
    assert!(message.contains("is not declared"), "got: {message}");
}

/// Insert(true) runs the table's OnInsert trigger; a table that declares
/// none inserts exactly as Insert() does.
#[test]
fn insert_true_without_an_oninsert_trigger_inserts() {
    let cu = r#"codeunit 50101 "Item Tests"
{
    procedure InsertWithTrigger(): Boolean
    var
        Item: Record "Item";
    begin
        Item.Init();
        Item."No." := 'X';
        Item.Insert(true);
        exit(Item.Get('X'));
    end;
}
"#;
    let result = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/ItemTests.al", cu)],
        "Item Tests",
        "InsertWithTrigger",
        vec![],
    );
    assert_eq!(ok(result), Value::Boolean(true));
}

#[test]
fn table_without_primary_key_is_rejected() {
    let table = r#"table 50140 "No Key"
{
    fields
    {
        field(1; Value; Integer) { }
    }
}
"#;
    let cu = r#"codeunit 50141 "No Key Tests"
{
    procedure Touch()
    var
        Rec: Record "No Key";
    begin
        Rec.Init();
    end;
}
"#;
    let result = run(
        &[("/ws/NoKey.al", table), ("/ws/NoKeyTests.al", cu)],
        "No Key Tests",
        "Touch",
        vec![],
    );
    let message = error_message(result);
    assert!(
        message.contains("keys section is missing"),
        "got: {message}"
    );
}

#[test]
fn two_record_vars_share_physical_table() {
    let cu = r#"codeunit 50101 "Item Tests"
{
    procedure SharedTable(): Text
    var
        Writer: Record "Item";
        Reader: Record "Item";
    begin
        Writer.Init();
        Writer."No." := 'SH';
        Writer.Description := 'Shared';
        Writer.Insert();
        Reader.Get('SH');
        exit(Reader.Description);
    end;
}
"#;
    let r = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/ItemTests.al", cu)],
        "Item Tests",
        "SharedTable",
        vec![],
    );
    assert_eq!(ok(r), Value::Text("Shared".into()));
}

/// A header table with several FlowFields over the detail table below, plus a
/// detail table with a composite primary key.
const SALES_DOC_TABLE: &str = r#"table 50120 "Sales Doc"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Balance; Decimal)
        {
            FieldClass = FlowField;
            CalcFormula = Sum("Sales Detail".Amount WHERE ("Doc No." = FIELD("No.")));
        }
        field(3; "Line Count"; Integer)
        {
            FieldClass = FlowField;
            CalcFormula = Count("Sales Detail" WHERE ("Doc No." = FIELD("No.")));
        }
        field(4; "Item Total"; Decimal)
        {
            FieldClass = FlowField;
            CalcFormula = Sum("Sales Detail".Amount WHERE ("Doc No." = FIELD("No."), Type = CONST(Item)));
        }
        field(5; "Big Total"; Decimal)
        {
            FieldClass = FlowField;
            CalcFormula = Sum("Sales Detail".Amount WHERE ("Doc No." = FIELD("No."), Amount = FILTER(>15)));
        }
        field(6; "Has Lines"; Boolean)
        {
            FieldClass = FlowField;
            CalcFormula = Exist("Sales Detail" WHERE ("Doc No." = FIELD("No.")));
        }
        field(7; "Max Amount"; Decimal)
        {
            FieldClass = FlowField;
            CalcFormula = Max("Sales Detail".Amount WHERE ("Doc No." = FIELD("No.")));
        }
        field(8; "Avg Amount"; Decimal)
        {
            FieldClass = FlowField;
            CalcFormula = Average("Sales Detail".Amount WHERE ("Doc No." = FIELD("No.")));
        }
    }
    keys
    {
        key(PK; "No.") { Clustered = true; }
    }
}
"#;

const SALES_DETAIL_TABLE: &str = r#"table 50121 "Sales Detail"
{
    fields
    {
        field(1; "Doc No."; Code[20]) { }
        field(2; "Line No."; Integer) { }
        field(3; Amount; Decimal) { }
        field(4; Type; Code[10]) { }
    }
    keys
    {
        key(PK; "Doc No.", "Line No.") { }
    }
}
"#;

/// Codeunit that seeds ORD1 (3 lines: 10/Item, 20/Service, 30/Item), an
/// unrelated ORD2 line (999), and an empty document EMPTY, then exposes each
/// FlowField read so a test can assert the computed value.
const FLOW_TESTS: &str = r#"codeunit 50122 "Flow Tests"
{
    procedure Seed()
    var
        Hdr: Record "Sales Doc";
        Det: Record "Sales Detail";
    begin
        Hdr.Init(); Hdr."No." := 'ORD1'; Hdr.Insert();
        Hdr.Init(); Hdr."No." := 'EMPTY'; Hdr.Insert();

        Det.Init(); Det."Doc No." := 'ORD1'; Det."Line No." := 1; Det.Amount := 10; Det.Type := 'Item'; Det.Insert();
        Det.Init(); Det."Doc No." := 'ORD1'; Det."Line No." := 2; Det.Amount := 20; Det.Type := 'Service'; Det.Insert();
        Det.Init(); Det."Doc No." := 'ORD1'; Det."Line No." := 3; Det.Amount := 30; Det.Type := 'Item'; Det.Insert();
        Det.Init(); Det."Doc No." := 'ORD2'; Det."Line No." := 1; Det.Amount := 999; Det.Type := 'Item'; Det.Insert();
    end;

    procedure SumViaCalcFields(): Decimal
    var
        Hdr: Record "Sales Doc";
    begin
        Seed();
        Hdr.Get('ORD1');
        Hdr.CalcFields(Balance);
        exit(Hdr.Balance);
    end;

    procedure CountOnRead(): Integer
    var
        Hdr: Record "Sales Doc";
    begin
        Seed();
        Hdr.Get('ORD1');
        Hdr.CalcFields("Line Count");
        exit(Hdr."Line Count");
    end;

    procedure FilteredConst(): Decimal
    var
        Hdr: Record "Sales Doc";
    begin
        Seed();
        Hdr.Get('ORD1');
        Hdr.CalcFields("Item Total");
        exit(Hdr."Item Total");
    end;

    procedure FilteredExpr(): Decimal
    var
        Hdr: Record "Sales Doc";
    begin
        Seed();
        Hdr.Get('ORD1');
        Hdr.CalcFields("Big Total");
        exit(Hdr."Big Total");
    end;

    procedure MaxOnRead(): Decimal
    var
        Hdr: Record "Sales Doc";
    begin
        Seed();
        Hdr.Get('ORD1');
        Hdr.CalcFields("Max Amount");
        exit(Hdr."Max Amount");
    end;

    procedure AvgOnRead(): Decimal
    var
        Hdr: Record "Sales Doc";
    begin
        Seed();
        Hdr.Get('ORD1');
        Hdr.CalcFields("Avg Amount");
        exit(Hdr."Avg Amount");
    end;

    procedure ExistTrue(): Boolean
    var
        Hdr: Record "Sales Doc";
    begin
        Seed();
        Hdr.Get('ORD1');
        Hdr.CalcFields("Has Lines");
        exit(Hdr."Has Lines");
    end;

    procedure EmptySum(): Decimal
    var
        Hdr: Record "Sales Doc";
    begin
        Seed();
        Hdr.Get('EMPTY');
        Hdr.CalcFields(Balance);
        exit(Hdr.Balance);
    end;

    procedure EmptyExist(): Boolean
    var
        Hdr: Record "Sales Doc";
    begin
        Seed();
        Hdr.Get('EMPTY');
        Hdr.CalcFields("Has Lines");
        exit(Hdr."Has Lines");
    end;
}
"#;

fn run_flow(proc: &str) -> Eval {
    run(
        &[
            ("/ws/SalesDoc.al", SALES_DOC_TABLE),
            ("/ws/SalesDetail.al", SALES_DETAIL_TABLE),
            ("/ws/FlowTests.al", FLOW_TESTS),
        ],
        "Flow Tests",
        proc,
        vec![],
    )
}

#[test]
fn flowfield_sum_via_calcfields() {
    assert_eq!(ok(run_flow("SumViaCalcFields")), Value::Decimal(dec!(60)));
}

#[test]
fn flowfield_count_on_read() {
    assert_eq!(ok(run_flow("CountOnRead")), Value::Integer(3));
}

#[test]
fn flowfield_filtered_const() {
    assert_eq!(ok(run_flow("FilteredConst")), Value::Decimal(dec!(40)));
}

#[test]
fn flowfield_filtered_expr() {
    assert_eq!(ok(run_flow("FilteredExpr")), Value::Decimal(dec!(50)));
}

#[test]
fn flowfield_max() {
    assert_eq!(ok(run_flow("MaxOnRead")), Value::Decimal(dec!(30)));
}

#[test]
fn flowfield_average() {
    assert_eq!(ok(run_flow("AvgOnRead")), Value::Decimal(dec!(20.0)));
}

#[test]
fn flowfield_exist_true() {
    assert_eq!(ok(run_flow("ExistTrue")), Value::Boolean(true));
}

#[test]
fn flowfield_empty_sum_is_zero() {
    assert_eq!(ok(run_flow("EmptySum")), Value::Decimal(dec!(0)));
}

#[test]
fn flowfield_empty_exist_is_false() {
    assert_eq!(ok(run_flow("EmptyExist")), Value::Boolean(false));
}

const MATH_LIB: &str = r#"codeunit 50200 "Math Lib"
{
    procedure Add(a: Integer; b: Integer): Integer
    begin
        exit(a + b);
    end;

    procedure Double(n: Integer): Integer
    begin
        exit(n * 2);
    end;
}
"#;

#[test]
fn codeunit_variable_dispatch_executes_real_body() {
    let caller = r#"codeunit 50201 "Caller"
{
    procedure Compute(): Integer
    var
        lib: Codeunit "Math Lib";
    begin
        exit(lib.Add(2, 3));
    end;
}
"#;
    let r = run(
        &[("/ws/MathLib.al", MATH_LIB), ("/ws/Caller.al", caller)],
        "Caller",
        "Compute",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(5));
}

#[test]
fn codeunit_variable_nested_calls() {
    let caller = r#"codeunit 50201 "Caller"
{
    procedure Compute(): Integer
    var
        lib: Codeunit "Math Lib";
    begin
        exit(lib.Double(lib.Add(2, 3)));
    end;
}
"#;
    let r = run(
        &[("/ws/MathLib.al", MATH_LIB), ("/ws/Caller.al", caller)],
        "Caller",
        "Compute",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(10)); // (2+3)*2
}

#[test]
fn rhs_expression_position_cross_object_dispatch() {
    let caller = r#"codeunit 50202 "Direct"
{
    procedure Compute(): Integer
    begin
        exit("Math Lib".Add(10, 20));
    end;
}
"#;
    let r = run(
        &[("/ws/MathLib.al", MATH_LIB), ("/ws/Direct.al", caller)],
        "Direct",
        "Compute",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(30));
}

#[test]
fn unresolved_codeunit_object_is_graceful_error() {
    let caller = r#"codeunit 50201 "Caller"
{
    procedure Compute(): Integer
    var
        lib: Codeunit "No Such Lib";
    begin
        exit(lib.Add(1, 2));
    end;
}
"#;
    let r = run(&[("/ws/Caller.al", caller)], "Caller", "Compute", vec![]);
    assert!(r.is_error(), "expected a graceful error, got {r:?}");
}

#[test]
fn list_add_get_count_via_dispatch() {
    let cu = r#"codeunit 50300 "List Tests"
{
    procedure Build(): Integer
    var
        items: List of [Integer];
    begin
        items.Add(10);
        items.Add(20);
        items.Add(30);
        exit(items.Count());
    end;
}
"#;
    let r = run(&[("/ws/ListTests.al", cu)], "List Tests", "Build", vec![]);
    assert_eq!(ok(r), Value::Integer(3));
}

#[test]
fn list_get_returns_element() {
    let cu = r#"codeunit 50300 "List Tests"
{
    procedure Second(): Text
    var
        items: List of [Text];
    begin
        items.Add('a');
        items.Add('b');
        items.Add('c');
        exit(items.Get(2));
    end;
}
"#;
    let r = run(&[("/ws/ListTests.al", cu)], "List Tests", "Second", vec![]);
    assert_eq!(ok(r), Value::Text("b".into()));
}

#[test]
fn list_contains() {
    let cu = r#"codeunit 50300 "List Tests"
{
    procedure HasIt(): Boolean
    var
        items: List of [Integer];
    begin
        items.Add(1);
        items.Add(2);
        exit(items.Contains(2));
    end;
}
"#;
    let r = run(&[("/ws/ListTests.al", cu)], "List Tests", "HasIt", vec![]);
    assert_eq!(ok(r), Value::Boolean(true));
}

#[test]
fn list_method_wrong_arity_is_rejected() {
    let cu = r#"codeunit 50300 "List Tests"
{
    procedure BadCount()
    var
        items: List of [Integer];
    begin
        items.Count(1);
    end;
}
"#;
    let result = run(
        &[("/ws/ListTests.al", cu)],
        "List Tests",
        "BadCount",
        vec![],
    );
    let message = error_message(result);
    assert!(message.contains("expects no arguments"), "got: {message}");
}

const SHARED_COLLECTIONS: &str = r#"codeunit 50301 "Shared Collections"
{
    procedure AssignedListIsShared(): Integer
    var
        First: List of [Integer];
        Second: List of [Integer];
    begin
        First.Add(1);
        Second := First;
        Second.Add(2);
        exit(First.Count());
    end;

    procedure ValueParameterShares(): Integer
    var
        Items: List of [Integer];
    begin
        AddTwo(Items);
        exit(Items.Count());
    end;

    local procedure AddTwo(Items: List of [Integer])
    begin
        Items.Add(1);
        Items.Add(2);
    end;

    procedure GetRangeCopies(): Text
    var
        First: List of [Integer];
        Copy: List of [Integer];
    begin
        First.AddRange(1, 2, 3);
        Copy := First.GetRange(1, First.Count());
        Copy.Add(4);
        exit(Format(First.Count()) + '/' + Format(Copy.Count()));
    end;

    procedure EmptyGetRange(): Integer
    var
        First: List of [Integer];
        Copy: List of [Integer];
    begin
        Copy := First.GetRange(1, First.Count());
        exit(Copy.Count());
    end;

    procedure RangeMethods(): Text
    var
        Items: List of [Text];
        Other: List of [Text];
        Item: Text;
        Result: Text;
    begin
        Items.AddRange('a', 'b', 'c', 'b');
        Other.Add('z');
        Items.AddRange(Other);
        Items.AddRange(Items);
        Items.RemoveRange(2, 5);
        Items.Reverse();
        foreach Item in Items do
            Result += Item;
        exit(Result + Format(Items.LastIndexOf('b')));
    end;

    procedure DictionaryIsShared(): Integer
    var
        First: Dictionary of [Code[10], Integer];
        Second: Dictionary of [Code[10], Integer];
    begin
        First.Add('A', 1);
        Second := First;
        Second.Add('B', 2);
        exit(First.Count());
    end;

    procedure KeysKeepTypeAndOrder(): Integer
    var
        Totals: Dictionary of [Integer, Integer];
        Key: Integer;
        Result: Integer;
    begin
        Totals.Add(10, 1);
        Totals.Add(2, 1);
        Totals.Add(7, 1);
        Totals.Remove(2);
        Totals.Add(2, 1);
        foreach Key in Totals.Keys() do
            Result := Result * 100 + Key;
        exit(Result);
    end;
}
"#;

/// A List or Dictionary was copied on assignment and by-value parameter
/// passing, where BC shares one instance: both are reference types.
#[test]
fn lists_and_dictionaries_are_reference_types() {
    let probe = |proc: &str| {
        ok(run(
            &[("/ws/Shared.al", SHARED_COLLECTIONS)],
            "Shared Collections",
            proc,
            vec![],
        ))
    };
    assert_eq!(probe("AssignedListIsShared"), Value::Integer(2));
    assert_eq!(probe("ValueParameterShares"), Value::Integer(2));
    assert_eq!(probe("GetRangeCopies"), Value::Text("3/4".into()));
    assert_eq!(probe("EmptyGetRange"), Value::Integer(0));
    assert_eq!(probe("DictionaryIsShared"), Value::Integer(2));
}

/// AddRange, GetRange, RemoveRange, Reverse and LastIndexOf, and Dictionary
/// keys that keep their type and insertion order.
#[test]
fn list_range_methods_and_typed_dictionary_keys() {
    let probe = |proc: &str| {
        ok(run(
            &[("/ws/Shared.al", SHARED_COLLECTIONS)],
            "Shared Collections",
            proc,
            vec![],
        ))
    };
    // a b c b z a b c b z -> remove 5 from 2 -> a b c b z -> reversed.
    assert_eq!(probe("RangeMethods"), Value::Text("zbcba4".into()));
    assert_eq!(probe("KeysKeepTypeAndOrder"), Value::Integer(100702));
}

const SEPARATE_DEFAULTS: &str = r#"codeunit 50305 "Separate Defaults"
{
    var
        GA, GB: List of [Integer];

    procedure MultiNameLocalLists(): Integer
    var
        A, B: List of [Integer];
    begin
        A.Add(1);
        exit(B.Count());
    end;

    procedure MultiNameLocalDicts(): Integer
    var
        A, B: Dictionary of [Integer, Integer];
    begin
        A.Add(1, 1);
        exit(B.Count());
    end;

    procedure MultiNameGlobalLists(): Integer
    begin
        GA.Add(1);
        exit(GB.Count());
    end;

    procedure MultiNameJson(): Text
    var
        A, B: JsonObject;
        T: Text;
    begin
        A.Add('x', 1);
        B.WriteTo(T);
        exit(T);
    end;

    procedure ArrayOfJson(): Text
    var
        A: array[2] of JsonObject;
        T: Text;
    begin
        A[1].Add('x', 1);
        A[2].WriteTo(T);
        exit(T);
    end;
}
"#;

#[test]
fn each_declared_name_and_array_element_gets_its_own_list_dictionary_or_json_value() {
    let probe = |proc: &str| {
        ok(run(
            &[("/ws/SeparateDefaults.al", SEPARATE_DEFAULTS)],
            "Separate Defaults",
            proc,
            vec![],
        ))
    };
    assert_eq!(probe("MultiNameLocalLists"), Value::Integer(0));
    assert_eq!(probe("MultiNameLocalDicts"), Value::Integer(0));
    assert_eq!(probe("MultiNameGlobalLists"), Value::Integer(0));
    assert_eq!(probe("MultiNameJson"), Value::Text("{}".into()));
    assert_eq!(probe("ArrayOfJson"), Value::Text("{}".into()));
}

const SHARED_TEXTBUILDERS: &str = r#"codeunit 50306 "Shared TextBuilders"
{
    procedure TextBuilderAssigned(): Text
    var
        A: TextBuilder;
        B: TextBuilder;
    begin
        A.Append('x');
        B := A;
        B.Append('y');
        exit(A.ToText());
    end;

    procedure TextBuilderByValue(): Text
    var
        A: TextBuilder;
    begin
        A.Append('x');
        AppendY(A);
        exit(A.ToText());
    end;

    local procedure AppendY(B: TextBuilder)
    begin
        B.Append('y');
    end;

    procedure TextBuilderMultiName(): Text
    var
        A, B: TextBuilder;
    begin
        A.Append('x');
        exit(B.ToText());
    end;
}
"#;

/// A TextBuilder is a reference type: assigning it, or passing it without
/// `var`, shares one builder. Each declared name still gets its own.
#[test]
fn textbuilders_are_shared_by_assignment_and_by_value_parameters() {
    let probe = |proc: &str| {
        ok(run(
            &[("/ws/SharedTextBuilders.al", SHARED_TEXTBUILDERS)],
            "Shared TextBuilders",
            proc,
            vec![],
        ))
    };
    assert_eq!(probe("TextBuilderAssigned"), Value::Text("xy".into()));
    assert_eq!(probe("TextBuilderByValue"), Value::Text("xy".into()));
    assert_eq!(probe("TextBuilderMultiName"), Value::Text(String::new()));
}

const TYPED_DICTIONARY_KEYS: &str = r#"codeunit 50307 "Typed Dictionary Keys"
{
    procedure CodeKeyFromText(): Text
    var
        D: Dictionary of [Code[20], Integer];
        K: Code[20];
    begin
        D.Add('abc', 1);
        if not D.ContainsKey('ABC') then
            exit('missing');
        foreach K in D.Keys() do
            exit(K);
    end;

    procedure CodeKeyFromCodeThenText(): Text
    var
        D: Dictionary of [Code[20], Integer];
        C: Code[20];
    begin
        C := 'xyz';
        D.Add(C, 1);
        if not D.ContainsKey('xyz') then
            exit('missing');
        exit('found');
    end;

    procedure ClearedKeepsKeyType(): Text
    var
        D: Dictionary of [Code[20], Integer];
    begin
        D.Add('x', 1);
        Clear(D);
        D.Add('abc', 1);
        if not D.ContainsKey('ABC') then
            exit('missing');
        exit('found');
    end;

    procedure LearnCharCounter(): Integer
    var
        counter: Dictionary of [Char, Integer];
    begin
        CountCharactersInCustomerName('abca', counter);
        exit(counter.Get('a'));
    end;

    procedure LearnCharCounterCount(): Text
    var
        counter: Dictionary of [Char, Integer];
        k: Char;
        r: Text;
    begin
        CountCharactersInCustomerName('abca', counter);
        foreach k in counter.Keys() do
            r += Format(k) + '=' + Format(counter.Get(k)) + ';';
        exit(Format(counter.Count()) + ':' + r);
    end;

    procedure CountCharactersInCustomerName(customerName: Text; counter: Dictionary of [Char, Integer])
    var
        i: Integer;
        c: Integer;
    begin
        for i := 1 to StrLen(customerName) do
            if counter.Get(customerName[i], c) then
                counter.Set(customerName[i], c + 1)
            else
                counter.Add(customerName[i], 1);
    end;

    procedure CharKeyFromIndex(): Text
    var
        counter: Dictionary of [Char, Integer];
        s: Text;
    begin
        s := 'abc';
        counter.Add(s[1], 1);
        if counter.ContainsKey('a') then
            exit('found');
        exit('missing');
    end;

    procedure TextKeyFromChar(): Text
    var
        D: Dictionary of [Text, Integer];
        s: Text;
    begin
        s := 'abc';
        D.Add(s[2], 1);
        if D.ContainsKey('b') then
            exit('found');
        exit('missing');
    end;
}
"#;

/// A key argument takes the dictionary's declared key type, as BC converts
/// any argument to its parameter type: Text to Code, one character of Text to
/// Char, and Char to Text.
#[test]
fn dictionary_keys_are_converted_to_the_declared_key_type() {
    let probe = |proc: &str| {
        ok(run(
            &[("/ws/TypedDictionaryKeys.al", TYPED_DICTIONARY_KEYS)],
            "Typed Dictionary Keys",
            proc,
            vec![],
        ))
    };
    assert_eq!(probe("CodeKeyFromText"), Value::Code("ABC".into()));
    assert_eq!(
        probe("CodeKeyFromCodeThenText"),
        Value::Text("found".into())
    );
    assert_eq!(probe("ClearedKeepsKeyType"), Value::Text("found".into()));
    assert_eq!(probe("LearnCharCounter"), Value::Integer(2));
    assert_eq!(
        probe("LearnCharCounterCount"),
        Value::Text("3:a=2;b=1;c=1;".into())
    );
    assert_eq!(probe("CharKeyFromIndex"), Value::Text("found".into()));
    assert_eq!(probe("TextKeyFromChar"), Value::Text("found".into()));
}

const VAR_RESULT_FORMS: &str = r#"codeunit 50308 "Var Result Forms"
{
    procedure ListGetVar(): Text
    var
        L: List of [Integer];
        V: Integer;
    begin
        L.AddRange(4, 5);
        if not L.Get(2, V) then
            exit('false');
        if L.Get(9, V) then
            exit('found 9');
        exit(Format(V));
    end;

    procedure ListGetVarStatement()
    var
        L: List of [Integer];
        V: Integer;
    begin
        L.Add(4);
        L.Get(2, V);
    end;

    procedure ListSetVar(): Text
    var
        L: List of [Integer];
        Old: Integer;
    begin
        L.AddRange(4, 5);
        L.Set(1, 7, Old);
        exit(Format(Old) + '/' + Format(L.Get(1)));
    end;

    procedure ListSetVarOutOfRange(): Text
    var
        L: List of [Integer];
        Old: Integer;
    begin
        L.Add(4);
        Old := 1;
        if L.Set(3, 7, Old) then
            exit('set');
        exit(Format(Old) + '/' + Format(L.Count()));
    end;

    procedure DictSetVar(): Text
    var
        D: Dictionary of [Integer, Integer];
        Old: Integer;
        Other: Integer;
        Replaced: Boolean;
    begin
        D.Add(1, 10);
        D.Set(1, 20, Old);
        Replaced := D.Set(2, 30, Other);
        exit(Format(Old) + '/' + Format(D.Get(1)) + '/' + Format(Replaced) + '/' + Format(D.Get(2)));
    end;
}
"#;

/// `List.Get(Index, var Result)`, `List.Set(Index, Value, var OldValue)` and
/// `Dictionary.Set(Key, Value, var OldValue)` write the element or the old
/// value to the variable and return whether it was there. A List index out
/// of range returns false, or raises when the call is a statement.
#[test]
fn var_forms_of_list_get_list_set_and_dictionary_set_run_locally() {
    let files = [("/ws/VarResultForms.al", VAR_RESULT_FORMS)];
    let probe = |proc: &str| ok(run(&files, "Var Result Forms", proc, vec![]));
    assert_eq!(probe("ListGetVar"), Value::Text("5".into()));
    assert_eq!(probe("ListSetVar"), Value::Text("4/7".into()));
    assert_eq!(probe("ListSetVarOutOfRange"), Value::Text("1/1".into()));
    assert_eq!(probe("DictSetVar"), Value::Text("10/20/No/30".into()));
    let message = error_message(run(
        &files,
        "Var Result Forms",
        "ListGetVarStatement",
        vec![],
    ));
    assert!(message.contains("index 2 out of range"), "got: {message}");
}

const LIST_RANGE_OVERLOADS: &str = r#"codeunit 50309 "List Range Overloads"
{
    procedure RemoveRangeUsed(): Text
    var
        L: List of [Integer];
    begin
        L.AddRange(1, 2);
        if not L.RemoveRange(5, 10) then
            exit('false/' + Format(L.Count()));
        exit('true');
    end;

    procedure RemoveRangeStatement()
    var
        L: List of [Integer];
    begin
        L.AddRange(1, 2);
        L.RemoveRange(5, 10);
    end;

    procedure AddRangeNested(): Text
    var
        Outer: List of [List of [Integer]];
        Inner: List of [Integer];
    begin
        Inner.AddRange(1, 2, 3);
        Outer.AddRange(Inner);
        exit(Format(Outer.Count()) + '/' + Format(Outer.Get(1).Count()));
    end;

    procedure AddRangeNestedEmpty(): Integer
    var
        Outer: List of [List of [Integer]];
        Inner: List of [Integer];
    begin
        Outer.AddRange(Inner);
        exit(Outer.Count());
    end;

    procedure AddRangeListOfLists(): Integer
    var
        Outer: List of [List of [Integer]];
        Other: List of [List of [Integer]];
        Inner: List of [Integer];
    begin
        Other.Add(Inner);
        Other.Add(Inner);
        Outer.AddRange(Other);
        exit(Outer.Count());
    end;

    procedure AddRangeAfterClear(): Integer
    var
        Outer: List of [List of [Integer]];
        Inner: List of [Integer];
    begin
        Outer.Add(Inner);
        Clear(Outer);
        Inner.AddRange(1, 2);
        Outer.AddRange(Inner);
        exit(Outer.Count());
    end;
}
"#;

/// `RemoveRange` returns false for a range out of bounds when its result is
/// used and raises as a statement. `AddRange` with one List argument adds its
/// elements for `AddRange(List of [T])`, and adds the list as one element
/// when the declared element type is a List, for `AddRange(T)`.
#[test]
fn removerange_result_and_addrange_overloads_follow_the_declared_types() {
    let files = [("/ws/ListRangeOverloads.al", LIST_RANGE_OVERLOADS)];
    let probe = |proc: &str| ok(run(&files, "List Range Overloads", proc, vec![]));
    assert_eq!(probe("RemoveRangeUsed"), Value::Text("false/2".into()));
    assert_eq!(probe("AddRangeNested"), Value::Text("1/3".into()));
    assert_eq!(probe("AddRangeNestedEmpty"), Value::Integer(1));
    assert_eq!(probe("AddRangeListOfLists"), Value::Integer(2));
    assert_eq!(probe("AddRangeAfterClear"), Value::Integer(1));
    let message = error_message(run(
        &files,
        "List Range Overloads",
        "RemoveRangeStatement",
        vec![],
    ));
    assert!(message.contains("out of range"), "got: {message}");
}

#[test]
fn compound_assignment_to_record_field_accumulates() {
    // Regression: `Rec.Amount += 5` must store Amount + 5, not the raw RHS.
    let cu = r#"codeunit 50101 "Item Tests"
{
    procedure Compound(): Decimal
    var
        Item: Record "Item";
    begin
        Item.Init();
        Item."No." := 'A';
        Item."Unit Price" := 19;
        Item."Unit Price" += 5;
        exit(Item."Unit Price");
    end;
}
"#;
    let r = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/ItemTests.al", cu)],
        "Item Tests",
        "Compound",
        vec![],
    );
    assert_eq!(ok(r), Value::Decimal(dec!(24)));
}

#[test]
fn statement_position_get_miss_errors() {
    // BC raises "The record does not exist" when a statement-position Get
    // misses; only `if Rec.Get(...) then` yields false.
    let cu = r#"codeunit 50101 "Item Tests"
{
    procedure GetMiss()
    var
        Item: Record "Item";
    begin
        Item.Get('NOPE');
    end;
}
"#;
    let result = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/ItemTests.al", cu)],
        "Item Tests",
        "GetMiss",
        vec![],
    );
    let message = error_message(result);
    assert!(message.contains("does not exist"), "got: {message}");
}

#[test]
fn expression_position_get_miss_returns_false() {
    let cu = r#"codeunit 50101 "Item Tests"
{
    procedure GetMissExpr(): Integer
    var
        Item: Record "Item";
    begin
        if Item.Get('NOPE') then
            exit(1);
        exit(0);
    end;
}
"#;
    let r = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/ItemTests.al", cu)],
        "Item Tests",
        "GetMissExpr",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(0));
}

#[test]
fn statement_position_findfirst_miss_errors() {
    let cu = r#"codeunit 50103 "Num Tests"
{
    procedure FindMiss()
    var
        Num: Record "Num";
    begin
        Num.FindFirst();
    end;
}
"#;
    let result = run(
        &[("/ws/Num.al", NUM_TABLE), ("/ws/NumTests.al", cu)],
        "Num Tests",
        "FindMiss",
        vec![],
    );
    let message = error_message(result);
    assert_eq!(message, "The Num table is empty.");
}

#[test]
fn expression_position_insert_duplicate_returns_false() {
    // `if Rec.Insert() then` must take the false branch on a duplicate key
    // instead of raising.
    let cu = r#"codeunit 50101 "Item Tests"
{
    procedure DupInsertExpr(): Integer
    var
        Item: Record "Item";
    begin
        Item."No." := 'X';
        Item.Insert();
        Item."No." := 'X';
        if Item.Insert() then
            exit(1);
        exit(0);
    end;
}
"#;
    let r = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/ItemTests.al", cu)],
        "Item Tests",
        "DupInsertExpr",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(0));
}

#[test]
fn record_variables_have_independent_filters_and_cursors() {
    // Two record variables of one table share the physical rows but each has
    // its own filter set and iteration cursor (BC semantics).
    let cu = r#"codeunit 50103 "Num Tests"
{
    procedure IndependentViews(): Integer
    var
        A: Record "Num";
        B: Record "Num";
        i: Integer;
    begin
        for i := 1 to 5 do begin
            A.Init();
            A."Entry No." := i;
            A.Insert();
        end;
        A.SetRange("Entry No.", 1, 2);
        B.SetRange("Entry No.", 4, 5);
        if A.Count() <> 2 then
            Error('A sees %1 rows after its own filter', A.Count());
        if B.Count() <> 2 then
            Error('B sees %1 rows after its own filter', B.Count());
        A.FindFirst();
        B.FindFirst();
        if A."Entry No." <> 1 then
            Error('A cursor moved by B: %1', A."Entry No.");
        if B."Entry No." <> 4 then
            Error('B cursor is wrong: %1', B."Entry No.");
        if A.Next() <> 1 then
            Error('A cursor lost its position');
        if A."Entry No." <> 2 then
            Error('A next row wrong: %1', A."Entry No.");
        exit(A.Count() + B.Count());
    end;
}
"#;
    let r = run(
        &[("/ws/Num.al", NUM_TABLE), ("/ws/NumTests.al", cu)],
        "Num Tests",
        "IndependentViews",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(4));
}

#[test]
fn unset_field_reads_typed_zero_and_matches_zero_filter() {
    // A never-assigned field is the field type's zero value in BC: reading it
    // participates in arithmetic and `SetRange(F, 0)` matches the row.
    let cu = r#"codeunit 50103 "Num Tests"
{
    procedure UnsetDefaults(): Decimal
    var
        Num: Record "Num";
    begin
        Num.Init();
        Num."Entry No." := 1;
        Num.Insert();
        Num.SetRange(Amount, 0);
        if Num.Count() <> 1 then
            Error('SetRange(Amount, 0) missed the unset row: %1', Num.Count());
        Num.FindFirst();
        exit(Num.Amount + 1);
    end;
}
"#;
    let r = run(
        &[("/ws/Num.al", NUM_TABLE), ("/ws/NumTests.al", cu)],
        "Num Tests",
        "UnsetDefaults",
        vec![],
    );
    assert_eq!(ok(r), Value::Decimal(dec!(1)));
}

#[test]
fn get_on_code_primary_key_is_caseless() {
    let cu = r#"codeunit 50101 "Item Tests"
{
    procedure CaselessGet(): Boolean
    var
        Item: Record "Item";
    begin
        Item."No." := 'abc';
        Item.Insert();
        exit(Item.Get('ABC'));
    end;
}
"#;
    let r = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/ItemTests.al", cu)],
        "Item Tests",
        "CaselessGet",
        vec![],
    );
    assert_eq!(ok(r), Value::Boolean(true));
}

#[test]
fn setfilter_placeholder_ten_is_not_corrupted_by_placeholder_one() {
    // `%10` must substitute the tenth value; ascending substitution used to
    // rewrite the `%1` prefix of `%10` first.
    let cu = r#"codeunit 50103 "Num Tests"
{
    procedure ManyPlaceholders(): Integer
    var
        Num: Record "Num";
        i: Integer;
    begin
        for i := 1 to 50 do begin
            Num.Init();
            Num."Entry No." := i;
            Num.Insert();
        end;
        Num.SetFilter("Entry No.", '%1|%2|%3|%4|%5|%6|%7|%8|%9|%10', 1, 2, 3, 4, 5, 6, 7, 8, 9, 42);
        if Num.Count() <> 10 then
            Error('placeholder filter matched %1 rows', Num.Count());
        Num.FindLast();
        exit(Num."Entry No.");
    end;
}
"#;
    let r = run(
        &[("/ws/Num.al", NUM_TABLE), ("/ws/NumTests.al", cu)],
        "Num Tests",
        "ManyPlaceholders",
        vec![],
    );
    assert_eq!(
        ok(r),
        Value::Integer(42),
        "%10 must map to the tenth value (42), not be corrupted into 10"
    );
}

#[test]
fn setfilter_value_containing_percent_one_stays_literal() {
    // Regression: substituted text must never be re-scanned. A `%2` value
    // whose text contains '%1' used to be corrupted by the later `%1` pass
    // (descending replace order), turning 'A%1B' into 'AXB'.
    let cu = r#"codeunit 50101 "Item Tests"
{
    procedure PercentLiteralValue(): Text
    var
        Item: Record "Item";
    begin
        Item.Init();
        Item."No." := 'K1';
        Item.Description := 'A%1B';
        Item.Insert();
        Item.Init();
        Item."No." := 'K2';
        Item.Description := 'AXB';
        Item.Insert();
        Item.SetFilter(Description, '%2', 'X', 'A%1B');
        if Item.Count() <> 1 then
            Error('filter matched %1 rows', Item.Count());
        Item.FindFirst();
        exit(Item.Description);
    end;
}
"#;
    let r = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/ItemTests.al", cu)],
        "Item Tests",
        "PercentLiteralValue",
        vec![],
    );
    assert_eq!(
        ok(r),
        Value::Text("A%1B".into()),
        "a substituted value containing '%1' must stay literal, not be rewritten by a later pass"
    );
}

#[test]
fn by_value_record_argument_does_not_share_the_caller_view() {
    // Regression: a by-value record parameter used to keep the caller's view
    // handle (RecordValue is Clone), so the callee's SetRange corrupted the
    // caller's filters. The callee must get its own fresh view.
    let cu = r#"codeunit 50103 "Num Tests"
{
    procedure CalleeFilters(Num: Record "Num")
    begin
        Num.SetRange("Entry No.", 9, 9);
        if Num.Count() <> 1 then
            Error('callee view expected 1 row, got %1', Num.Count());
    end;

    procedure ByValueKeepsCallerView(): Integer
    var
        Num: Record "Num";
        i: Integer;
    begin
        for i := 1 to 10 do begin
            Num.Init();
            Num."Entry No." := i;
            Num.Insert();
        end;
        Num.SetRange("Entry No.", 1, 4);
        CalleeFilters(Num);
        exit(Num.Count());
    end;
}
"#;
    let r = run(
        &[("/ws/Num.al", NUM_TABLE), ("/ws/NumTests.al", cu)],
        "Num Tests",
        "ByValueKeepsCallerView",
        vec![],
    );
    assert_eq!(
        ok(r),
        Value::Integer(4),
        "the caller's SetRange(1,4) must survive a by-value call that sets its own filter"
    );
}

#[test]
fn by_value_record_argument_carries_the_callers_buffer() {
    // Regression: giving the callee a *fresh* view fixed the shared-filter bug
    // but handed it an EMPTY buffer. BC passes a record by value as a copy, so
    // unsaved field assignments made by the caller (no Insert) are visible in
    // the callee — while its filters/cursor stay independent.
    let cu = r#"codeunit 50103 "Num Tests"
{
    procedure ReadCopiedBuffer(Num: Record "Num"): Decimal
    begin
        // The callee's own filter must not leak back to the caller.
        Num.SetRange("Entry No.", 9, 9);
        exit(Num."Entry No." + Num.Amount);
    end;

    procedure ByValuePassesBuffer(): Integer
    var
        Num: Record "Num";
        Copied: Decimal;
        i: Integer;
    begin
        for i := 1 to 10 do begin
            Num.Init();
            Num."Entry No." := i;
            Num.Insert();
        end;
        Num.SetRange("Entry No.", 1, 4);
        // Buffer values that were never written to the table.
        Num.Init();
        Num."Entry No." := 42;
        Num.Amount := 8;
        Copied := ReadCopiedBuffer(Num);
        if Copied <> 50 then
            Error('callee saw buffer %1, expected 50', Copied);
        if Num."Entry No." <> 42 then
            Error('the caller buffer must be untouched, got %1', Num."Entry No.");
        exit(Num.Count());
    end;
}
"#;
    let r = run(
        &[("/ws/Num.al", NUM_TABLE), ("/ws/NumTests.al", cu)],
        "Num Tests",
        "ByValuePassesBuffer",
        vec![],
    );
    assert_eq!(
        ok(r),
        Value::Integer(4),
        "the by-value copy carries the caller's buffer, and its SetRange must not touch the \
         caller's filters"
    );
}

#[test]
fn deleteall_removes_only_filtered_rows() {
    let cu = r#"codeunit 50103 "Num Tests"
{
    procedure DeleteFiltered(): Integer
    var
        Num: Record "Num";
        i: Integer;
    begin
        for i := 1 to 10 do begin
            Num.Init();
            Num."Entry No." := i;
            Num.Insert();
        end;
        Num.SetRange("Entry No.", 1, 4);
        Num.DeleteAll();
        Num.Reset();
        exit(Num.Count());
    end;
}
"#;
    let r = run(
        &[("/ws/Num.al", NUM_TABLE), ("/ws/NumTests.al", cu)],
        "Num Tests",
        "DeleteFiltered",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(6));
}

const FLAGGED_TABLE: &str = r#"table 50130 "Flagged"
{
    fields
    {
        field(1; "Id"; Integer) { }
        field(2; Flag; Boolean) { }
    }
    keys
    {
        key(PK; "Id") { }
    }
}
"#;

const FLAG_HDR_TABLE: &str = r#"table 50131 "Flag Hdr"
{
    fields
    {
        field(1; "Id"; Integer) { }
        field(2; FlagCount; Integer)
        {
            FieldClass = FlowField;
            CalcFormula = Count("Flagged" WHERE (Flag = CONST(true)));
        }
    }
    keys
    {
        key(PK; "Id") { }
    }
}
"#;

#[test]
fn flowfield_boolean_const_matches_boolean_cells() {
    // Regression: `WHERE(Flag = CONST(true))` used to compare Text("true")
    // against Boolean cells and match nothing.
    let cu = r#"codeunit 50132 "Flag Tests"
{
    procedure CountFlagged(): Integer
    var
        Row: Record "Flagged";
        Hdr: Record "Flag Hdr";
    begin
        Row.Init(); Row."Id" := 1; Row.Flag := true; Row.Insert();
        Row.Init(); Row."Id" := 2; Row.Flag := false; Row.Insert();
        Row.Init(); Row."Id" := 3; Row.Flag := true; Row.Insert();
        Hdr.CalcFields(FlagCount);
        exit(Hdr.FlagCount);
    end;
}
"#;
    let r = run(
        &[
            ("/ws/Flagged.al", FLAGGED_TABLE),
            ("/ws/FlagHdr.al", FLAG_HDR_TABLE),
            ("/ws/FlagTests.al", cu),
        ],
        "Flag Tests",
        "CountFlagged",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(2));
}

#[test]
fn temporary_record_uses_the_table_name_without_the_temporary_keyword() {
    let cu = r#"codeunit 50133 "Temp Name Tests"
{
    procedure CountRows(): Integer
    var
        TempItem: Record "Item" temporary;
    begin
        TempItem.Init();
        TempItem."No." := 'A';
        TempItem.Insert();
        exit(TempItem.Count());
    end;
}
"#;
    let r = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/TempName.al", cu)],
        "Temp Name Tests",
        "CountRows",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(1));
}

#[test]
fn each_temporary_record_variable_has_its_own_rows() {
    // BC gives every temporary record variable a private in-memory table: rows
    // in one are invisible to a second temporary variable over the same table
    // and to the persistent table.
    let cu = r#"codeunit 50134 "Temp Isolation Tests"
{
    procedure Expected(): Integer
    var
        TempA: Record "Item" temporary;
        TempB: Record "Item" temporary;
        Persistent: Record "Item";
    begin
        TempA.Init(); TempA."No." := 'A'; TempA.Insert();
        TempA.Init(); TempA."No." := 'B'; TempA.Insert();
        TempB.Init(); TempB."No." := 'C'; TempB.Insert();
        Persistent.Init(); Persistent."No." := 'D'; Persistent.Insert();
        exit(TempA.Count() * 100 + TempB.Count() * 10 + Persistent.Count());
    end;
}
"#;
    let r = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/TempIsolation.al", cu)],
        "Temp Isolation Tests",
        "Expected",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(211));
}

const STATE_ENUM: &str = r#"enum 50110 "My State"
{
    value(0; Open) { }
    value(1; Released) { }
    value(2; Closed) { }
}
"#;

/// A table with an Enum field and an Option field, neither with an InitValue.
const TICKET_TABLE: &str = r#"table 50111 "Ticket"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Status; Enum "My State") { }
        field(3; Priority; Option)
        {
            OptionMembers = Low,High;
        }
        field(4; "Posting Date"; Date) { }
    }
    keys
    {
        key(PK; "No.") { }
    }
}
"#;

#[test]
fn unassigned_enum_field_reads_as_its_ordinal_zero_member() {
    // BC zero-initialises an Enum field, so a row inserted without assigning
    // Status is Open, matches SetRange(Status, Status::Open), and compares
    // equal to Status::Open.
    let cu = r#"codeunit 50135 "Enum Zero Tests"
{
    procedure OpenRowsAndEquality(): Integer
    var
        Ticket: Record "Ticket";
        Found: Integer;
    begin
        Ticket.Init();
        Ticket."No." := 'A';
        Ticket.Insert();
        Ticket.Reset();
        Ticket.SetRange(Status, "My State"::Open);
        Found := Ticket.Count() * 10;
        Ticket.Reset();
        Ticket.FindFirst();
        if Ticket.Status = "My State"::Open then
            Found := Found + 1;
        exit(Found);
    end;
}
"#;
    let r = run(
        &[
            ("/ws/MyState.al", STATE_ENUM),
            ("/ws/Ticket.al", TICKET_TABLE),
            ("/ws/EnumZero.al", cu),
        ],
        "Enum Zero Tests",
        "OpenRowsAndEquality",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(11));
}

#[test]
fn unassigned_option_field_reads_as_its_first_member() {
    let cu = r#"codeunit 50136 "Option Zero Tests"
{
    procedure PriorityOrdinal(): Integer
    var
        Ticket: Record "Ticket";
    begin
        Ticket.Init();
        Ticket."No." := 'A';
        Ticket.Insert();
        Ticket.Reset();
        Ticket.FindFirst();
        exit(Ticket.Priority + 0);
    end;
}
"#;
    let r = run(
        &[
            ("/ws/MyState.al", STATE_ENUM),
            ("/ws/Ticket.al", TICKET_TABLE),
            ("/ws/OptionZero.al", cu),
        ],
        "Option Zero Tests",
        "PriorityOrdinal",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(0));
}

#[test]
fn setfilter_accepts_date_placeholders() {
    // The range a Date SetFilter selects must be the range SetRange selects.
    let cu = r#"codeunit 50137 "Date Filter Tests"
{
    procedure FilterAndRange(): Integer
    var
        Ticket: Record "Ticket";
        Filtered: Integer;
    begin
        Ticket.Init(); Ticket."No." := 'A'; Ticket."Posting Date" := 20240101D; Ticket.Insert();
        Ticket.Init(); Ticket."No." := 'B'; Ticket."Posting Date" := 20240615D; Ticket.Insert();
        Ticket.Init(); Ticket."No." := 'C'; Ticket."Posting Date" := 20241231D; Ticket.Insert();
        Ticket.Reset();
        Ticket.SetFilter("Posting Date", '%1..%2', 20240101D, 20240630D);
        Filtered := Ticket.Count();
        Ticket.Reset();
        Ticket.SetRange("Posting Date", 20240101D, 20240630D);
        exit(Filtered * 10 + Ticket.Count());
    end;
}
"#;
    let r = run(
        &[
            ("/ws/MyState.al", STATE_ENUM),
            ("/ws/Ticket.al", TICKET_TABLE),
            ("/ws/DateFilter.al", cu),
        ],
        "Date Filter Tests",
        "FilterAndRange",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(22));
}

#[test]
fn setfilter_accepts_option_placeholders() {
    // BC filters an option field by ordinal, so '%1|%2' over two enum members
    // selects exactly the rows holding those two ordinals.
    let cu = r#"codeunit 50138 "Option Filter Tests"
{
    procedure OpenOrReleased(): Integer
    var
        Ticket: Record "Ticket";
    begin
        Ticket.Init(); Ticket."No." := 'A'; Ticket.Status := "My State"::Open; Ticket.Insert();
        Ticket.Init(); Ticket."No." := 'B'; Ticket.Status := "My State"::Released; Ticket.Insert();
        Ticket.Init(); Ticket."No." := 'C'; Ticket.Status := "My State"::Closed; Ticket.Insert();
        Ticket.Reset();
        Ticket.SetFilter(Status, '%1|%2', "My State"::Open, "My State"::Released);
        exit(Ticket.Count());
    end;
}
"#;
    let r = run(
        &[
            ("/ws/MyState.al", STATE_ENUM),
            ("/ws/Ticket.al", TICKET_TABLE),
            ("/ws/OptionFilter.al", cu),
        ],
        "Option Filter Tests",
        "OpenOrReleased",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(2));
}

#[test]
fn assigning_past_a_code_field_capacity_is_an_error() {
    // "No." is Code[20]. BC traps the overflow at the assignment.
    let cu = r#"codeunit 50139 "Field Length Tests"
{
    procedure Overflow(): Integer
    var
        Item: Record "Item";
    begin
        Item.Init();
        Item."No." := 'THIS-CODE-IS-WAY-LONGER-THAN-TWENTY';
        exit(1);
    end;
}
"#;
    let message = error_message(run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/FieldLength.al", cu)],
        "Field Length Tests",
        "Overflow",
        vec![],
    ));
    assert!(
        message.contains("35") && message.contains("20"),
        "expected a length overflow naming both lengths, got: {message}"
    );
}

#[test]
fn assigning_past_a_local_text_capacity_is_an_error() {
    let cu = r#"codeunit 50140 "Local Length Tests"
{
    procedure Overflow(): Integer
    var
        Short: Text[5];
    begin
        Short := 'abcdefgh';
        exit(1);
    end;
}
"#;
    let message = error_message(run(
        &[("/ws/LocalLength.al", cu)],
        "Local Length Tests",
        "Overflow",
        vec![],
    ));
    assert!(
        message.contains('8') && message.contains('5'),
        "expected a length overflow naming both lengths, got: {message}"
    );
}

#[test]
fn a_code_value_is_trimmed_and_fits_its_capacity() {
    // A Code variable's length is the text without leading or trailing spaces,
    // so '  ABCDE  ' is five characters and fits Code[5].
    let cu = r#"codeunit 50141 "Code Trim Tests"
{
    procedure Trimmed(): Text
    var
        Short: Code[5];
    begin
        Short := '  abcde  ';
        exit(Short);
    end;
}
"#;
    let r = run(
        &[("/ws/CodeTrim.al", cu)],
        "Code Trim Tests",
        "Trimmed",
        vec![],
    );
    assert_eq!(ok(r), Value::Code("ABCDE".to_string()));
}

#[test]
fn insert_without_a_primary_key_assignment_stores_the_blank_key() {
    // BC inserts a row whose Code key is '' and only rejects the second such
    // insert as a duplicate.
    let cu = r#"codeunit 50142 "Blank Key Tests"
{
    procedure BlankThenDuplicate(): Integer
    var
        Item: Record "Item";
        Found: Integer;
    begin
        Item.Init();
        Item.Description := 'blank key row';
        Item.Insert();
        Item.Reset();
        Found := Item.Count() * 10;
        Item.Init();
        if not Item.Insert(false) then
            Found := Found + 1;
        exit(Found);
    end;
}
"#;
    let r = run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/BlankKey.al", cu)],
        "Blank Key Tests",
        "BlankThenDuplicate",
        vec![],
    );
    assert_eq!(ok(r), Value::Integer(11));
}

const AMT_LINE_TABLE: &str = r#"table 50143 "Amt Line"
{
    fields
    {
        field(1; "Id"; Integer) { }
        field(2; Amount; Decimal) { }
    }
    keys
    {
        key(PK; "Id") { }
    }
}
"#;

const AMT_HDR_TABLE: &str = r#"table 50144 "Amt Hdr"
{
    fields
    {
        field(1; "Id"; Integer) { }
        field(2; MinAmount; Decimal)
        {
            FieldClass = FlowField;
            CalcFormula = Min("Amt Line".Amount);
        }
    }
    keys
    {
        key(PK; "Id") { }
    }
}
"#;

#[test]
fn flowfield_min_counts_rows_that_never_assigned_the_field() {
    // A row inserted without assigning Amount holds the field's zero, so Min
    // over rows with Amount = 5 and Amount unassigned is 0, not 5.
    let cu = r#"codeunit 50145 "Min Zero Tests"
{
    procedure MinAmount(): Decimal
    var
        Line: Record "Amt Line";
        Hdr: Record "Amt Hdr";
    begin
        Line.Init(); Line."Id" := 1; Line.Amount := 5; Line.Insert();
        Line.Init(); Line."Id" := 2; Line.Insert();
        Hdr.CalcFields(MinAmount);
        exit(Hdr.MinAmount);
    end;
}
"#;
    let r = run(
        &[
            ("/ws/AmtLine.al", AMT_LINE_TABLE),
            ("/ws/AmtHdr.al", AMT_HDR_TABLE),
            ("/ws/MinZero.al", cu),
        ],
        "Min Zero Tests",
        "MinAmount",
        vec![],
    );
    assert_eq!(ok(r), Value::Decimal(dec!(0)));
}

const EXPECTED_ERROR_CODEUNIT: &str = r#"codeunit 50146 "Expected Error Tests"
{
    var
        Assert: Codeunit "Library Assert";

    procedure Boom()
    begin
        Error('The order must have a customer');
    end;

    procedure Matching(): Integer
    begin
        asserterror Boom();
        Assert.ExpectedError('must have a customer');
        exit(1);
    end;

    procedure Mismatched(): Integer
    begin
        asserterror Boom();
        Assert.ExpectedError('a completely different message');
        exit(1);
    end;

    procedure NoErrorAtAll(): Integer
    begin
        Assert.ExpectedError('anything');
        exit(1);
    end;
}
"#;

#[test]
fn assert_expected_error_matches_a_substring_of_the_caught_error() {
    let files = [("/ws/ExpectedError.al", EXPECTED_ERROR_CODEUNIT)];
    assert_eq!(
        ok(run(&files, "Expected Error Tests", "Matching", vec![])),
        Value::Integer(1)
    );

    let mismatch = error_message(run(&files, "Expected Error Tests", "Mismatched", vec![]));
    assert!(
        mismatch.contains("Assert.ExpectedError failed")
            && mismatch.contains("The order must have a customer"),
        "expected the BC failure message naming both texts, got: {mismatch}"
    );

    let none = error_message(run(&files, "Expected Error Tests", "NoErrorAtAll", vec![]));
    assert!(
        none.contains("has not been thrown") || none.contains("Assert.ExpectedError failed"),
        "expected a thrown-nothing failure, got: {none}"
    );
}

const POINT_LEDGER: &str = r#"table 50150 "Point Ledger"
{
    fields
    {
        field(1; "Entry No."; Integer) { }
        field(2; Member; Code[20]) { }
        field(3; Points; Decimal) { }
    }
    keys
    {
        key(PK; "Entry No.") { Clustered = true; }
    }
}
"#;

const POINT_CALC: &str = r#"codeunit 50151 "Point Calc"
{
    procedure Add(EntryNo: Integer; MemberCode: Code[20]; Amount: Decimal)
    var
        Ledger: Record "Point Ledger";
    begin
        Ledger.Init();
        Ledger."Entry No." := EntryNo;
        Ledger.Member := MemberCode;
        Ledger.Points := Amount;
        Ledger.Insert();
    end;

    procedure BalanceOfA(): Decimal
    var
        Ledger: Record "Point Ledger";
    begin
        Add(1, 'A', 10);
        Add(2, 'B', 5);
        Add(3, 'A', 32.5);
        Ledger.SetRange(Member, 'A');
        Ledger.CalcSums(Points);
        exit(Ledger.Points);
    end;

    procedure NothingMatches(): Decimal
    var
        Ledger: Record "Point Ledger";
    begin
        Add(1, 'A', 10);
        Ledger.SetRange(Member, 'Z');
        Ledger.CalcSums(Points);
        exit(Ledger.Points);
    end;
}
"#;

/// CalcSums was unsupported, so any test using it was routed to live BC.
#[test]
fn calcsums_totals_the_filtered_rows() {
    let run_calc = |proc: &str| {
        run(
            &[("/ws/Ledger.al", POINT_LEDGER), ("/ws/Calc.al", POINT_CALC)],
            "Point Calc",
            proc,
            vec![],
        )
    };
    assert_eq!(ok(run_calc("BalanceOfA")), Value::Decimal(dec!(42.5)));
    assert_eq!(ok(run_calc("NothingMatches")), Value::Decimal(dec!(0)));
}

/// `case true of Points >= 1000:` evaluated only `Points` of each label and
/// compared it with `true`, so every value fell through to `else`.
#[test]
fn case_true_of_compares_each_label_expression() {
    let src = r#"codeunit 50160 Probe
{
    procedure Tier(Points: Decimal): Text
    begin
        case true of
            Points >= 1000:
                exit('GOLD');
            Points >= 100:
                exit('SILVER');
            else
                exit('NONE');
        end;
    end;
}
"#;
    let tier = |points: Value| ok(run(&[("/ws/P.al", src)], "Probe", "Tier", vec![points]));
    assert_eq!(tier(Value::Decimal(dec!(1000))), Value::Text("GOLD".into()));
    assert_eq!(
        tier(Value::Decimal(dec!(150))),
        Value::Text("SILVER".into())
    );
    assert_eq!(tier(Value::Integer(99)), Value::Text("NONE".into()));
}

const BUILTIN_PROBE: &str = r#"codeunit 50170 "Builtin Probe"
{
    procedure DelStrOf(): Text
    begin
        exit(DelStr('ABCDEF', 2, 3) + '|' + DelStr('ABCDEF', 4));
    end;

    procedure Extremes(): Decimal
    begin
        exit(Maximum(3, 7.5) - Minimum(4, -2));
    end;

    procedure ArrayLength(): Integer
    var
        Slots: array[4] of Integer;
    begin
        exit(ArrayLen(Slots));
    end;

    procedure ArrayElements(): Integer
    var
        Slots: array[4] of Integer;
        i: Integer;
        Total: Integer;
    begin
        for i := 1 to ArrayLen(Slots) do
            Slots[i] := i * 10;
        Slots[i - 1] += 5;
        for i := 1 to 4 do
            Total += Slots[i];
        exit(Total + Slots[i - 2 + 1]);
    end;

    procedure ArrayOutOfBounds(): Integer
    var
        Slots: array[2] of Integer;
    begin
        exit(Slots[3]);
    end;

    procedure TextCharacters(): Text
    var
        Word: Text;
        Tag: Code[10];
    begin
        Word := 'cat';
        Word[1] := 'b';
        Tag := 'AB';
        Tag[2] := 'z';
        exit(Word + Format(Word[3]) + Tag);
    end;

    procedure CalcDateOf(Formula: Text; Day: Integer; Month: Integer; Year: Integer): Date
    begin
        exit(CalcDate(Formula, DMY2Date(Day, Month, Year)));
    end;

    procedure Dwy(Day: Integer; Month: Integer; Year: Integer; What: Integer): Integer
    begin
        exit(Date2DWY(DMY2Date(Day, Month, Year), What));
    end;

    procedure EvaluateInteger(Input: Text): Integer
    var
        Parsed: Integer;
    begin
        Parsed := -1;
        if not Evaluate(Parsed, Input) then
            exit(-99);
        exit(Parsed);
    end;

    procedure EvaluateAsStatement()
    var
        Parsed: Decimal;
    begin
        Evaluate(Parsed, 'not a number');
    end;

    procedure ListInsert(): Text
    var
        Names: List of [Text];
        Name: Text;
        Joined: Text;
    begin
        Names.Add('a');
        Names.Add('c');
        Names.Insert(2, 'b');
        Names.Insert(4, 'd');
        foreach Name in Names do
            Joined += Name;
        exit(Joined);
    end;

    procedure DictGet(): Text
    var
        Prices: Dictionary of [Code[20], Decimal];
        Price: Decimal;
        Found: Text;
    begin
        Prices.Add('A', 12.5);
        if Prices.Get('A', Price) then
            Found := Format(Price);
        if not Prices.Get('Z', Price) then
            Found += '|missing';
        exit(Found);
    end;
}
"#;

fn probe(proc: &str, args: Vec<Value>) -> Eval {
    run(
        &[("/ws/Probe.al", BUILTIN_PROBE)],
        "Builtin Probe",
        proc,
        args,
    )
}

/// DelStr, Maximum/Minimum and ArrayLen were unsupported, so any test using
/// them was routed to live BC.
#[test]
fn text_and_numeric_builtins_run_locally() {
    assert_eq!(ok(probe("DelStrOf", vec![])), Value::Text("AEF|ABC".into()));
    assert_eq!(ok(probe("Extremes", vec![])), Value::Decimal(dec!(9.5)));
    assert_eq!(ok(probe("ArrayLength", vec![])), Value::Integer(4));
}

/// Array variables were never bound, so `Slots[i]` failed as an unbound
/// identifier.
#[test]
fn array_elements_and_text_characters_read_and_write() {
    // 10 + 20 + 35 + 40 = 105, plus Slots[3] = 35.
    assert_eq!(ok(probe("ArrayElements", vec![])), Value::Integer(140));
    let out_of_bounds = error_message(probe("ArrayOutOfBounds", vec![]));
    assert!(
        out_of_bounds.contains("index 3 is outside"),
        "{out_of_bounds}"
    );
    assert_eq!(
        ok(probe("TextCharacters", vec![])),
        Value::Text("battAZ".into())
    );
}

#[test]
fn calcdate_applies_each_term_and_clamps_month_ends() {
    use crate::interpreter::value::al_days_from_ymd;
    let calc = |formula: &str, (d, m, y): (i64, i64, i64)| {
        ok(probe(
            "CalcDateOf",
            vec![
                Value::Text(formula.into()),
                Value::Integer(d),
                Value::Integer(m),
                Value::Integer(y),
            ],
        ))
    };
    let date = |d, m, y| Value::Date(al_days_from_ymd(y, m, d));
    assert_eq!(calc("<+1M>", (31, 1, 2026)), date(28, 2, 2026));
    assert_eq!(calc("<CM>", (10, 2, 2028)), date(29, 2, 2028));
    assert_eq!(calc("<-CM>", (10, 2, 2026)), date(1, 2, 2026));
    assert_eq!(calc("<CM+1D>", (10, 12, 2026)), date(1, 1, 2027));
    assert_eq!(calc("<-1W>", (7, 1, 2026)), date(31, 12, 2025));
    assert_eq!(calc("<CQ>", (5, 8, 2026)), date(30, 9, 2026));
    assert_eq!(calc("<-CY+1Y>", (5, 8, 2026)), date(1, 1, 2027));
    // 24 Sep 2026 is a Thursday: the week ends on Sunday the 27th.
    assert_eq!(calc("<CW>", (24, 9, 2026)), date(27, 9, 2026));
    // checks-A5.md round 4, D8-8.
    assert!(error_message(calc_err("<1X>")).contains("should include a time unit"));
}

fn calc_err(formula: &str) -> Eval {
    probe(
        "CalcDateOf",
        vec![
            Value::Text(formula.into()),
            Value::Integer(1),
            Value::Integer(1),
            Value::Integer(2026),
        ],
    )
}

#[test]
fn date2dwy_gives_weekday_iso_week_and_its_year() {
    let dwy = |d, m, y, what| {
        ok(probe(
            "Dwy",
            vec![
                Value::Integer(d),
                Value::Integer(m),
                Value::Integer(y),
                Value::Integer(what),
            ],
        ))
    };
    // Thursday 24 Sep 2026, ISO week 39.
    assert_eq!(dwy(24, 9, 2026, 1), Value::Integer(4));
    assert_eq!(dwy(24, 9, 2026, 2), Value::Integer(39));
    // Friday 1 Jan 2027 belongs to week 53 of 2026.
    assert_eq!(dwy(1, 1, 2027, 1), Value::Integer(5));
    assert_eq!(dwy(1, 1, 2027, 2), Value::Integer(53));
    assert_eq!(dwy(1, 1, 2027, 3), Value::Integer(2026));
    // Monday 29 Dec 2025 is in week 1 of 2026.
    assert_eq!(dwy(29, 12, 2025, 2), Value::Integer(1));
    assert_eq!(dwy(29, 12, 2025, 3), Value::Integer(2026));
}

/// Evaluate writes the parsed value to its var argument, answers false in an
/// expression and raises as a statement, as BC does.
#[test]
fn evaluate_writes_back_or_fails_by_position() {
    let evaluate = |input: &str| ok(probe("EvaluateInteger", vec![Value::Text(input.into())]));
    assert_eq!(evaluate(" 42 "), Value::Integer(42));
    assert_eq!(evaluate("4x2"), Value::Integer(-99));
    let raised = error_message(probe("EvaluateAsStatement", vec![]));
    assert!(
        raised.contains("The value \"not a number\" can't be evaluated into type Decimal."),
        "{raised}"
    );
}

#[test]
fn list_insert_and_dictionary_get_with_var_run_locally() {
    assert_eq!(ok(probe("ListInsert", vec![])), Value::Text("abcd".into()));
    assert_eq!(
        ok(probe("DictGet", vec![])),
        Value::Text("12.5|missing".into())
    );
}

const POINT_RESET: &str = r#"codeunit 50152 "Point Reset"
{
    procedure ZeroMemberA(): Decimal
    var
        Calc: Codeunit "Point Calc";
        Ledger: Record "Point Ledger";
    begin
        Calc.Add(1, 'A', 10);
        Calc.Add(2, 'B', 5);
        Calc.Add(3, 'A', 7);
        Ledger.SetRange(Member, 'A');
        Ledger.ModifyAll(Points, 0);
        Ledger.Reset();
        Ledger.CalcSums(Points);
        exit(Ledger.Points);
    end;

    procedure ModifyKey()
    var
        Ledger: Record "Point Ledger";
    begin
        Ledger.ModifyAll("Entry No.", 9);
    end;
}
"#;

/// ModifyAll was unsupported, so any test using it was routed to live BC.
#[test]
fn modifyall_sets_the_field_on_filtered_rows_only() {
    let files = [
        ("/ws/Ledger.al", POINT_LEDGER),
        ("/ws/Calc.al", POINT_CALC),
        ("/ws/Reset.al", POINT_RESET),
    ];
    assert_eq!(
        ok(run(&files, "Point Reset", "ZeroMemberA", vec![])),
        Value::Decimal(dec!(5))
    );
    let refused = error_message(run(&files, "Point Reset", "ModifyKey", vec![]));
    assert!(refused.contains("part of the primary key"), "{refused}");
}

const CHAIN_PROBE: &str = r#"codeunit 50190 Chain
{
    procedure SplitCount(): Integer
    var
        S: Text;
    begin
        S := 'a,b';
        exit(S.Split(',').Count());
    end;

    procedure TrimThenUpper(): Text
    var
        S: Text;
    begin
        S := ' a,b ';
        exit(S.Trim().ToUpper());
    end;

    procedure FormatThenPad(): Text
    begin
        exit(Format(12).PadLeft(4, '0') + '|' + 'ab'.PadRight(3) + '|');
    end;

    procedure FieldThenUpper(): Text
    var
        Item: Record Item;
    begin
        Item."No." := 'X1';
        Item.Description := 'hello';
        exit(Item.Description.ToUpper());
    end;

    procedure SplitElementTrimmed(): Text
    var
        S: Text;
        Parts: List of [Text];
    begin
        S := 'a, b ,c';
        Parts := S.Split(',');
        exit(Parts.Get(2).Trim() + S.Remove(2, 1).Split(' ').Get(1));
    end;

    procedure ElementCharacter(): Text
    var
        S: Text;
    begin
        S := 'ab,cd';
        exit(Format(S.Split(',').Get(2)[2]));
    end;

    procedure UnsupportedStep(): Text
    var
        S: Text;
    begin
        exit(Format(S.Trim().IndexOfAny('x')));
    end;
}
"#;

/// Only the last call of a chain ran, on the first receiver: `S.Trim().ToUpper()`
/// answered ' A,B ' and `S.Split(',').Count()` failed to find an object 'S'.
#[test]
fn chained_calls_apply_every_step_in_order() {
    let chain = |proc: &str| {
        run(
            &[("/ws/Chain.al", CHAIN_PROBE), ("/ws/Item.al", ITEM_TABLE)],
            "Chain",
            proc,
            vec![],
        )
    };
    assert_eq!(ok(chain("SplitCount")), Value::Integer(2));
    assert_eq!(ok(chain("TrimThenUpper")), Value::Text("A,B".into()));
    assert_eq!(ok(chain("FormatThenPad")), Value::Text("0012|ab |".into()));
    assert_eq!(ok(chain("FieldThenUpper")), Value::Text("HELLO".into()));
    assert_eq!(ok(chain("SplitElementTrimmed")), Value::Text("ba".into()));
    assert_eq!(ok(chain("ElementCharacter")), Value::Text("d".into()));
    let unsupported = error_message(chain("UnsupportedStep"));
    assert!(
        unsupported
            .contains("Not supported by the local runtime: Text.IndexOfAny in a chained call"),
        "{unsupported}"
    );
}

const POINT_ORDER: &str = r#"codeunit 50153 "Point Order"
{
    procedure Order(): Text
    var
        Calc: Codeunit "Point Calc";
        Ledger: Record "Point Ledger";
        Seen: Text;
    begin
        Calc.Add(1, 'A', 5);
        Calc.Add(2, 'B', 9);
        Calc.Add(3, 'C', 5);
        Ledger.SetCurrentKey(Points);
        Ledger.Ascending(false);
        if Ledger.Ascending() then
            exit('still ascending');
        if Ledger.FindSet() then
            repeat
                Seen += Ledger.Member;
            until Ledger.Next() = 0;
        Ledger.Reset();
        Ledger.FindFirst();
        exit(Seen + '|' + Ledger.Member);
    end;
}
"#;

/// Ascending was unsupported, so a test sorting backwards went to live BC.
/// Descending order reverses ties on the current key too.
#[test]
fn ascending_false_iterates_the_key_backwards_until_reset() {
    let files = [
        ("/ws/Ledger.al", POINT_LEDGER),
        ("/ws/Calc.al", POINT_CALC),
        ("/ws/Order.al", POINT_ORDER),
    ];
    assert_eq!(
        ok(run(&files, "Point Order", "Order", vec![])),
        Value::Text("BCA|A".into())
    );
}

const ENUM_PROBE: &str = r#"codeunit 50192 "Enum Probe"
{
    procedure AssignedFormat(): Text
    var
        C: Enum Colour;
    begin
        C := Colour::Blue;
        exit(Format(C));
    end;

    procedure UnassignedIsOrdinalZero(): Boolean
    var
        C: Enum Colour;
    begin
        exit(C = Colour::Red);
    end;

    procedure AsInteger(): Integer
    var
        C: Enum Colour;
    begin
        C := Colour::Blue;
        exit(C.AsInteger());
    end;

    procedure ValueAsInteger(): Integer
    begin
        exit(Colour::Blue.AsInteger() + Enum::Colour::Blue.AsInteger());
    end;

    procedure FromIntegerAndNames(): Text
    var
        C: Enum Colour;
    begin
        C := Enum::Colour.FromInteger(3);
        exit(Format(C) + Format(Enum::Colour.Names().Count()));
    end;

    procedure UnassignedFormatAndNames(): Text
    var
        C: Enum Colour;
    begin
        exit(Format(C) + '|' + C.Names().Get(2));
    end;

    procedure CaseOnEnum(): Integer
    var
        C: Enum Colour;
    begin
        C := Enum::Colour::Blue;
        case C of
            Colour::Red: exit(1);
            Colour::Blue: exit(2);
        end;
    end;
}
"#;

const COLOUR_ENUM: &str =
    "enum 50191 Colour\n{\n    value(0; Red) { }\n    value(3; Blue) { }\n}\n";

/// `Enum` variables were never bound, so assigning one failed as an
/// undeclared identifier, and no enum method ran locally.
#[test]
fn enum_variables_and_methods_run_locally() {
    let call = |proc: &str| {
        ok(run(
            &[("/ws/Probe.al", ENUM_PROBE), ("/ws/Colour.al", COLOUR_ENUM)],
            "Enum Probe",
            proc,
            vec![],
        ))
    };
    assert_eq!(call("AssignedFormat"), Value::Text("Blue".into()));
    assert_eq!(call("UnassignedIsOrdinalZero"), Value::Boolean(true));
    assert_eq!(call("AsInteger"), Value::Integer(3));
    assert_eq!(call("CaseOnEnum"), Value::Integer(2));
    assert_eq!(call("ValueAsInteger"), Value::Integer(6));
    assert_eq!(call("FromIntegerAndNames"), Value::Text("Blue2".into()));
    assert_eq!(
        call("UnassignedFormatAndNames"),
        Value::Text("Red|Blue".into())
    );
}

const MISC_PROBE: &str = r#"codeunit 50193 "Misc Probe"
{
    procedure Builder(): Text
    var
        B: TextBuilder;
    begin
        B.Append('ab');
        B.AppendLine('c');
        B.Insert(1, '>');
        B.Replace('b', 'B');
        B.Remove(2, 1);
        exit(Format(B.Length()) + '|' + B.ToText().TrimEnd());
    end;

    procedure Guids(): Text
    var
        Id: Guid;
        Seen: Text;
    begin
        if IsNullGuid(Id) then
            Seen := 'null';
        Id := CreateGuid();
        if not IsNullGuid(Id) then
            Seen += '|created';
        exit(Seen);
    end;

    procedure RenameAndTest(): Text
    var
        Item: Record Item;
    begin
        Item.Init();
        Item."No." := 'A';
        Item.Description := 'Chair';
        Item.Insert();
        Item.Rename('B');
        if Item.Get('A') then
            exit('old key still there');
        Item.Get('B');
        Item.TestField(Description);
        Item.TestField(Description, 'Chair');
        exit(Item."No.");
    end;

    procedure TestFieldEmpty()
    var
        Item: Record Item;
    begin
        Item.Init();
        Item."No." := 'C';
        Item.TestField("Unit Price");
    end;

    procedure TestFieldValue()
    var
        Item: Record Item;
    begin
        Item.Init();
        Item.Description := 'Chair';
        Item.TestField(Description, 'Table');
    end;
}
"#;

/// TextBuilder, CreateGuid, IsNullGuid, Rename and TestField were
/// unsupported, so tests using them were routed to live BC.
#[test]
fn textbuilder_guids_rename_and_testfield_run_locally() {
    let call = |proc: &str| {
        run(
            &[("/ws/Misc.al", MISC_PROBE), ("/ws/Item.al", ITEM_TABLE)],
            "Misc Probe",
            proc,
            vec![],
        )
    };
    // '>' + 'aBc' + CRLF, then the 'a' at position 2 removed: '>Bc' + CRLF.
    assert_eq!(ok(call("Builder")), Value::Text("5|>Bc".into()));
    assert_eq!(ok(call("Guids")), Value::Text("null|created".into()));
    assert_eq!(ok(call("RenameAndTest")), Value::Code("B".into()));
    let empty = error_message(call("TestFieldEmpty"));
    assert!(
        empty.contains("Unit Price must have a value in Item"),
        "{empty}"
    );
    let wrong = error_message(call("TestFieldValue"));
    assert_eq!(
        wrong,
        "Description must be equal to 'Table'  in Item: No.=. Current value is 'Chair'."
    );
}

const MEMBER_TABLE: &str = r#"table 50180 "Tour Member"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Name; Text[50])
        {
            trigger OnValidate()
            begin
                "Search Name" := UpperCase(Name);
                if Name <> xRec.Name then
                    Changes += 1;
            end;
        }
        field(3; "Search Name"; Code[50]) { }
        field(4; Balance; Decimal) { }
        field(5; Changes; Integer) { }
        field(6; "Item No."; Code[20]) { TableRelation = Item; }
        field(7; "Last Balance"; Decimal) { }
    }
    keys
    {
        key(PK; "No.") { Clustered = true; }
    }

    trigger OnInsert()
    begin
        if Balance = 0 then
            Balance := 100;
    end;

    trigger OnModify()
    begin
        "Last Balance" := xRec.Balance;
    end;

    trigger OnDelete()
    begin
        if Balance > 0 then
            Error('Cannot delete %1 with a balance', "No.");
    end;

    procedure Deposit(Amount: Decimal): Decimal
    begin
        Balance += Amount;
        Touch();
        exit(Balance);
    end;

    local procedure Touch()
    begin
        TestField(Name);
    end;
}
"#;

const MEMBER_PROBE: &str = r#"codeunit 50194 "Member Probe"
{
    procedure ValidateRunsOnValidate(): Text
    var
        Member: Record "Tour Member";
    begin
        Member.Init();
        Member."No." := 'M1';
        Member.Validate(Name, 'alice');
        Member.Validate(Name, 'alice');
        Member.Validate(Name, 'bob');
        exit(Member."Search Name" + '|' + Format(Member.Changes));
    end;

    procedure InsertTrueRunsOnInsert(): Text
    var
        Member: Record "Tour Member";
        Plain: Record "Tour Member";
    begin
        Member."No." := 'M1';
        Member.Insert(true);
        Plain."No." := 'M2';
        Plain.Insert();
        Member.Get('M1');
        Plain.Get('M2');
        exit(Format(Member.Balance) + '|' + Format(Plain.Balance));
    end;

    procedure ModifyTrueSeesStoredRow(): Decimal
    var
        Member: Record "Tour Member";
    begin
        Member."No." := 'M1';
        Member.Balance := 10;
        Member.Insert();
        Member.Balance := 25;
        Member.Modify(true);
        Member.Get('M1');
        exit(Member."Last Balance");
    end;

    procedure DeleteTrueCanRefuse()
    var
        Member: Record "Tour Member";
    begin
        Member."No." := 'M1';
        Member.Insert(true);
        Member.Delete(true);
    end;

    procedure TableProcedure(): Decimal
    var
        Member: Record "Tour Member";
    begin
        Member."No." := 'M1';
        Member.Name := 'x';
        Member.Balance := 5;
        exit(Member.Deposit(7) + Member.Balance);
    end;

    procedure TableProcedureRaises(): Decimal
    var
        Member: Record "Tour Member";
    begin
        exit(Member.Deposit(1));
    end;

    procedure RelationChecked(): Text
    var
        Item: Record Item;
        Member: Record "Tour Member";
    begin
        Item."No." := 'CHAIR';
        Item.Insert();
        Member.Validate("Item No.", 'CHAIR');
        Member.Validate("Item No.", '');
        exit('ok');
    end;

    procedure RelationRefused()
    var
        Member: Record "Tour Member";
    begin
        Member.Validate("Item No.", 'TABLE');
    end;
}
"#;

/// Tables with triggers were refused outright and none of their code ran
/// locally: no OnValidate, no Insert(true) trigger, no table procedures,
/// and bare field names in table code were unbound identifiers.
#[test]
fn table_triggers_validate_and_procedures_run_on_the_record() {
    let call = |proc: &str| {
        run(
            &[
                ("/ws/Member.al", MEMBER_TABLE),
                ("/ws/Probe.al", MEMBER_PROBE),
                ("/ws/Item.al", ITEM_TABLE),
            ],
            "Member Probe",
            proc,
            vec![],
        )
    };
    // alice (a change from blank), alice again (no change), bob (a change).
    assert_eq!(
        ok(call("ValidateRunsOnValidate")),
        Value::Text("BOB|2".into())
    );
    assert_eq!(
        ok(call("InsertTrueRunsOnInsert")),
        Value::Text("100|0".into())
    );
    assert_eq!(
        ok(call("ModifyTrueSeesStoredRow")),
        Value::Decimal(dec!(10))
    );
    let refused = error_message(call("DeleteTrueCanRefuse"));
    assert!(
        refused.contains("Cannot delete M1 with a balance"),
        "{refused}"
    );
    // Deposit returns 12 and leaves Balance at 12 on the caller's record.
    assert_eq!(ok(call("TableProcedure")), Value::Decimal(dec!(24)));
    let untested = error_message(call("TableProcedureRaises"));
    assert!(untested.contains("Name must have a value"), "{untested}");
    assert_eq!(ok(call("RelationChecked")), Value::Text("ok".into()));
    let missing = error_message(call("RelationRefused"));
    assert!(
        missing.contains("cannot be found in the related table (Item)"),
        "{missing}"
    );
}

const EVENT_PUBLISHER: &str = r#"codeunit 50170 Publisher
{
    procedure Post(var Total: Integer; Label: Text): Integer
    begin
        OnBeforePost(Total, Label);
        exit(Total);
    end;

    procedure Bonus(): Integer
    begin
        exit(100);
    end;

    [IntegrationEvent(true, false)]
    local procedure OnBeforePost(var Total: Integer; Label: Text)
    begin
    end;
}
"#;

const EVENT_SUBSCRIBERS: &str = r#"codeunit 50171 Subscribers
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::Publisher, 'OnBeforePost', '', false, false)]
    local procedure AddTen(var Total: Integer)
    begin
        Total += 10;
    end;

    [EventSubscriber(ObjectType::Codeunit, Codeunit::Publisher, 'OnBeforePost', '', false, false)]
    local procedure AddFromSender(sender: Codeunit Publisher; var Total: Integer)
    begin
        Total += sender.Bonus();
    end;

    [EventSubscriber(ObjectType::Codeunit, 50170, 'OnBeforePost', '', false, false)]
    local procedure AddLabelLength(Label: Text; var Total: Integer)
    begin
        Total += StrLen(Label);
    end;

    [EventSubscriber(ObjectType::Table, Database::"Tour Member", 'OnAfterInsertEvent', '', false, false)]
    local procedure StampInsert(var Rec: Record "Tour Member"; RunTrigger: Boolean)
    begin
        if Rec.IsTemporary() or (Rec."No." = 'MOD') then
            exit;
        Rec."Last Balance" := 999;
        Rec.Modify();
    end;

    [EventSubscriber(ObjectType::Table, Database::"Tour Member", 'OnAfterModifyEvent', '', false, false)]
    local procedure ReportChange(var Rec: Record "Tour Member"; var xRec: Record "Tour Member")
    begin
        if Rec."No." = 'MOD' then
            Error('changed %1 to %2', xRec.Balance, Rec.Balance);
    end;

    [EventSubscriber(ObjectType::Table, Database::"Tour Member", 'OnBeforeValidateEvent', 'Name', false, false)]
    local procedure RefuseBlankName(var Rec: Record "Tour Member")
    begin
        if Rec.Name = '' then
            Error('A name is required');
    end;
}
"#;

const MANUAL_SUBSCRIBERS: &str = r#"codeunit 50173 "Manual Subscribers"
{
    EventSubscriberInstance = Manual;

    [EventSubscriber(ObjectType::Codeunit, Codeunit::Publisher, 'OnBeforePost', '', false, false)]
    local procedure AddThousand(var Total: Integer)
    begin
        Total += 1000;
    end;
}
"#;

const EVENT_PROBE: &str = r#"codeunit 50172 "Event Probe"
{
    procedure PostRunsSubscribers(): Integer
    var
        P: Codeunit Publisher;
        Total: Integer;
    begin
        Total := 1;
        P.Post(Total, 'abc');
        exit(Total);
    end;

    procedure InsertRaisesTableEvent(): Text
    var
        Member: Record "Tour Member";
        Temp: Record "Tour Member" temporary;
    begin
        Member."No." := 'M1';
        Member.Insert();
        Member.Get('M1');
        Temp."No." := 'T1';
        Temp.Insert();
        Temp.Get('T1');
        exit(Format(Member."Last Balance") + '|' + Format(Temp."Last Balance"));
    end;

    procedure ModifySubscriberSeesStoredRow()
    var
        Member: Record "Tour Member";
    begin
        Member."No." := 'MOD';
        Member.Balance := 10;
        Member.Insert();
        Member.Balance := 25;
        Member.Modify();
    end;

    procedure ValidateRaisesFieldEvent()
    var
        Member: Record "Tour Member";
    begin
        Member.Validate(Name, '');
    end;
}
"#;

/// Subscribers never ran locally, yet the router followed the publisher's
/// edges to them and kept such tests local: a test that relied on one
/// failed here and passed on BC.
#[test]
fn events_run_their_automatic_subscribers() {
    let call = |proc: &str| {
        run(
            &[
                ("/ws/Publisher.al", EVENT_PUBLISHER),
                ("/ws/Subscribers.al", EVENT_SUBSCRIBERS),
                ("/ws/Manual.al", MANUAL_SUBSCRIBERS),
                ("/ws/Member.al", MEMBER_TABLE),
                ("/ws/Item.al", ITEM_TABLE),
                ("/ws/Probe.al", EVENT_PROBE),
            ],
            "Event Probe",
            proc,
            vec![],
        )
    };
    // 1 + 10 (by name) + 100 (from the sender) + 3 (by ID, 'abc'); the
    // manual subscriber is unbound.
    assert_eq!(ok(call("PostRunsSubscribers")), Value::Integer(114));
    assert_eq!(
        ok(call("InsertRaisesTableEvent")),
        Value::Text("999|0".into())
    );
    // OnAfterModifyEvent's xRec is the row as stored before the Modify.
    let changed = error_message(call("ModifySubscriberSeesStoredRow"));
    assert!(changed.contains("changed 10 to 25"), "{changed}");
    let refused = error_message(call("ValidateRaisesFieldEvent"));
    assert!(refused.contains("A name is required"), "{refused}");
}

const RENAMED_MEMBER_TABLE: &str = r#"table 50260 "Renamed Member"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; "Renamed From"; Code[20]) { }
    }
    keys
    {
        key(PK; "No.") { }
    }

    trigger OnRename()
    var
        Logger: Codeunit "Rename Logger";
    begin
        if StrLen("No.") < 3 then
            Error('%1 is too short', "No.");
        Logger.Add('OnRename', "No.", xRec."No.");
        "Renamed From" := xRec."No.";
    end;
}
"#;

const RENAME_LOG_TABLE: &str = r#"table 50261 "Rename Log"
{
    fields
    {
        field(1; "Entry No."; Integer) { }
        field(2; Step; Text[30]) { }
        field(3; "Rec No."; Code[20]) { }
        field(4; "xRec No."; Code[20]) { }
    }
    keys
    {
        key(PK; "Entry No.") { }
    }
}
"#;

const RENAME_LOGGER: &str = r#"codeunit 50262 "Rename Logger"
{
    procedure Add(Step: Text; RecNo: Code[20]; XRecNo: Code[20])
    var
        Log: Record "Rename Log";
    begin
        Log."Entry No." := Log.Count() + 1;
        Log.Step := Step;
        Log."Rec No." := RecNo;
        Log."xRec No." := XRecNo;
        Log.Insert();
    end;

    procedure Read(): Text
    var
        Log: Record "Rename Log";
        Seen: Text;
    begin
        if Log.FindSet() then
            repeat
                Seen += Log.Step + ':' + Log."Rec No." + '<-' + Log."xRec No." + '|';
            until Log.Next() = 0;
        exit(Seen);
    end;
}
"#;

const RENAME_SUBSCRIBERS: &str = r#"codeunit 50263 "Rename Subscribers"
{
    [EventSubscriber(ObjectType::Table, Database::"Renamed Member", 'OnBeforeRenameEvent', '', false, false)]
    local procedure BeforeRename(var Rec: Record "Renamed Member"; var xRec: Record "Renamed Member"; RunTrigger: Boolean)
    var
        Logger: Codeunit "Rename Logger";
    begin
        Logger.Add('Before', Rec."No.", xRec."No.");
    end;

    [EventSubscriber(ObjectType::Table, Database::"Renamed Member", 'OnAfterRenameEvent', '', false, false)]
    local procedure AfterRename(var Rec: Record "Renamed Member"; var xRec: Record "Renamed Member"; RunTrigger: Boolean)
    var
        Logger: Codeunit "Rename Logger";
    begin
        Logger.Add('After', Rec."No.", xRec."No.");
    end;
}
"#;

const RENAME_PROBE: &str = r#"codeunit 50264 "Rename Probe"
{
    procedure RenameSeesBothKeys(): Text
    var
        Member: Record "Renamed Member";
        Logger: Codeunit "Rename Logger";
    begin
        Member."No." := 'OLD';
        Member.Insert();
        Member.Rename('NEW');
        Member.Get('NEW');
        exit(Logger.Read() + Member."Renamed From");
    end;

    procedure RenameToShortKey()
    var
        Member: Record "Renamed Member";
    begin
        Member."No." := 'LONGKEY';
        Member.Insert();
        Member.Rename('AB');
    end;

    procedure FailedRenameKeepsTheOldKey(): Text
    var
        Member: Record "Renamed Member";
        Other: Record "Renamed Member";
    begin
        Other."No." := 'TAKEN';
        Other.Insert();
        Member."No." := 'OLD';
        Member.Insert();
        if Member.Rename('TAKEN') then
            exit('renamed onto an existing key');
        exit(Member."No.");
    end;
}
"#;

/// In Business Central `Rec` holds the new key and `xRec` the row as stored
/// in OnBeforeRenameEvent, OnRename and OnAfterRenameEvent, and Rename
/// writes what OnRename sets on `Rec`. OnRename ran before the key changed,
/// so `Rec` held the old key there and in OnBeforeRenameEvent.
#[test]
fn rename_code_sees_the_new_key_as_rec_and_the_stored_row_as_xrec() {
    let call = |proc: &str| {
        run(
            &[
                ("/ws/RenamedMember.al", RENAMED_MEMBER_TABLE),
                ("/ws/RenameLog.al", RENAME_LOG_TABLE),
                ("/ws/RenameLogger.al", RENAME_LOGGER),
                ("/ws/RenameSubscribers.al", RENAME_SUBSCRIBERS),
                ("/ws/RenameProbe.al", RENAME_PROBE),
            ],
            "Rename Probe",
            proc,
            vec![],
        )
    };
    assert_eq!(
        ok(call("RenameSeesBothKeys")),
        Value::Text("Before:NEW<-OLD|OnRename:NEW<-OLD|After:NEW<-OLD|OLD".into())
    );
    let refused = error_message(call("RenameToShortKey"));
    assert!(refused.contains("AB is too short"), "{refused}");
    // Server rows rec.rename.existing.if and rec.rename.existing.used: a
    // Rename onto a key the table holds raises even where its value is used.
    assert_eq!(
        error_message(call("FailedRenameKeepsTheOldKey")),
        "The record in table Renamed Member already exists. Identification fields and values: No.='TAKEN'"
    );
}

const PLAIN_TABLE: &str = r#"table 50270 "Plain"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; "Parent No."; Code[20]) { TableRelation = Plain; }
    }
    keys
    {
        key(PK; "No.") { }
    }
}
"#;

const PLAIN_ENTRY_TABLE: &str = r#"table 50271 "Plain Entry"
{
    fields
    {
        field(1; "Entry No."; Integer) { }
        field(2; "Plain No."; Code[20]) { TableRelation = "Plain"; }
    }
    keys
    {
        key(PK; "Entry No.") { }
    }
}
"#;

const PLAIN_LINE_TABLE: &str = r#"table 50272 "Plain Line"
{
    fields
    {
        field(1; "Plain No."; Code[20]) { TableRelation = "Plain"."No."; }
        field(2; "Line No."; Integer) { }
    }
    keys
    {
        key(PK; "Plain No.", "Line No.") { }
    }
}
"#;

const PLAIN_PROBE: &str = r#"codeunit 50273 "Plain Probe"
{
    procedure RenameCascades(): Text
    var
        P: Record "Plain";
        Child: Record "Plain";
        Entry: Record "Plain Entry";
        Line: Record "Plain Line";
        Other: Record "Plain Entry";
    begin
        P."No." := 'OLD';
        P.Insert();
        Child."No." := 'CHILD';
        Child."Parent No." := 'OLD';
        Child.Insert();
        Entry."Entry No." := 1;
        Entry."Plain No." := 'OLD';
        Entry.Insert();
        Other."Entry No." := 2;
        Other."Plain No." := 'ELSE';
        Other.Insert();
        Line."Plain No." := 'OLD';
        Line."Line No." := 10000;
        Line.Insert();
        P.Rename('NEW');
        Entry.Get(1);
        Other.Get(2);
        Child.Get('CHILD');
        if Line.Get('OLD', 10000) then
            exit('the line kept the old key');
        Line.Get('NEW', 10000);
        exit(Entry."Plain No." + '|' + Other."Plain No." + '|' + Child."Parent No." + '|' + Line."Plain No.");
    end;

    procedure RenameLine()
    var
        Line: Record "Plain Line";
    begin
        Line."Plain No." := 'A';
        Line."Line No." := 1;
        Line.Insert();
        Line.Rename('A', 2);
    end;

    procedure TemporaryRenameStaysLocal(): Text
    var
        P: Record "Plain" temporary;
        Entry: Record "Plain Entry";
    begin
        P."No." := 'OLD';
        P.Insert();
        Entry."Entry No." := 1;
        Entry."Plain No." := 'OLD';
        Entry.Insert();
        P.Rename('NEW');
        Entry.Get(1);
        exit(Entry."Plain No.");
    end;
}
"#;

/// Rename "updates the primary key value in all related tables": every
/// field whose plain TableRelation names the renamed key gets the new value,
/// and a row whose key holds it moves. A temporary record has no related
/// rows.
#[test]
fn rename_updates_the_fields_that_relate_to_the_key() {
    let call = |proc: &str| {
        run(
            &[
                ("/ws/Plain.al", PLAIN_TABLE),
                ("/ws/PlainEntry.al", PLAIN_ENTRY_TABLE),
                ("/ws/PlainLine.al", PLAIN_LINE_TABLE),
                ("/ws/PlainProbe.al", PLAIN_PROBE),
            ],
            "Plain Probe",
            proc,
            vec![],
        )
    };
    assert_eq!(
        ok(call("RenameCascades")),
        Value::Text("NEW|ELSE|NEW|NEW".into())
    );
    assert_eq!(
        ok(call("TemporaryRenameStaysLocal")),
        Value::Code("OLD".into())
    );
}

/// A relation the local rename cannot follow makes the rename an error that
/// names it, where a silent rename would leave the related rows behind.
#[test]
fn rename_refuses_a_relation_it_cannot_follow() {
    let conditional = r#"table 50274 "Plain Usage"
{
    fields
    {
        field(1; "Entry No."; Integer) { }
        field(2; Kind; Option) { OptionMembers = Plain,Other; }
        field(3; "No."; Code[20]) { TableRelation = if (Kind = const(Plain)) Plain; }
    }
    keys
    {
        key(PK; "Entry No.") { }
    }
}
"#;
    let result = run(
        &[
            ("/ws/Plain.al", PLAIN_TABLE),
            ("/ws/PlainEntry.al", PLAIN_ENTRY_TABLE),
            ("/ws/PlainLine.al", PLAIN_LINE_TABLE),
            ("/ws/PlainUsage.al", conditional),
            ("/ws/PlainProbe.al", PLAIN_PROBE),
        ],
        "Plain Probe",
        "RenameCascades",
        vec![],
    );
    let refused = error_message(result);
    assert!(
        refused.contains("field No. of table Plain Usage") && refused.contains("cannot follow"),
        "{refused}"
    );
    let line_ref = r#"table 50275 "Line Ref"
{
    fields
    {
        field(1; "Entry No."; Integer) { }
        field(2; "Line No."; Integer) { TableRelation = "Plain Line"."Line No."; }
    }
    keys
    {
        key(PK; "Entry No.") { }
    }
}
"#;
    let result = run(
        &[
            ("/ws/Plain.al", PLAIN_TABLE),
            ("/ws/PlainEntry.al", PLAIN_ENTRY_TABLE),
            ("/ws/PlainLine.al", PLAIN_LINE_TABLE),
            ("/ws/LineRef.al", line_ref),
            ("/ws/PlainProbe.al", PLAIN_PROBE),
        ],
        "Plain Probe",
        "RenameLine",
        vec![],
    );
    let refused = error_message(result);
    assert!(refused.contains("composite primary key"), "{refused}");
}

/// A table then a codeunit in one file: the codeunit's calls took the
/// file's first object (the table) as their identity and read globals from
/// the whole file, failing as "stateful codeunit 'Tour Member'". Label
/// globals were never bound.
#[test]
fn second_object_of_a_file_runs_as_itself_with_its_label_globals() {
    let file = r#"table 50195 "Greeting Log"
{
    fields
    {
        field(1; "No."; Integer) { }
    }
    keys
    {
        key(PK; "No.") { }
    }
    var
        TableCounter: Integer;
}

codeunit 50196 "Greeter"
{
    var
        GreetingLbl: Label 'Hello %1, it''s %2', Comment = '%1 = name, %2 = day';

    procedure Greet(): Text
    begin
        exit(Compose('Ann'));
    end;

    local procedure Compose(Name: Text): Text
    begin
        exit(StrSubstNo(GreetingLbl, Name, 'Monday'));
    end;
}
"#;
    assert_eq!(
        ok(run(&[("/ws/Greeter.al", file)], "Greeter", "Greet", vec![])),
        Value::Text("Hello Ann, it's Monday".into())
    );
}

const JSON_PROBE: &str = r#"codeunit 50197 "Json Probe"
{
    procedure BuildAndWrite(): Text
    var
        Customer: JsonObject;
        Address: JsonObject;
        Lines: JsonArray;
        Out: Text;
    begin
        Customer.Add('name', 'Ann');
        Customer.Add('balance', 12.5);
        Customer.Add('vip', true);
        Address.Add('city', 'Oslo');
        Customer.Add('address', Address);
        Lines.Add(1);
        Lines.Add('two');
        Customer.Add('lines', Lines);
        // Address was added by reference: later changes show in Customer.
        Address.Add('zip', '0150');
        Customer.WriteTo(Out);
        exit(Out);
    end;

    procedure ReadAndNavigate(): Text
    var
        Doc: JsonObject;
        Token: JsonToken;
        Items: JsonArray;
        Total: Decimal;
        i: Integer;
    begin
        if not Doc.ReadFrom('{"order":{"no":"SO1","items":[{"qty":2,"price":1.25},{"qty":1,"price":10}]}}') then
            exit('unreadable');
        Doc.SelectToken('$.order.items', Token);
        Items := Token.AsArray();
        for i := 0 to Items.Count() - 1 do begin
            Items.Get(i, Token);
            Total += Token.AsObject().GetDecimal('qty') * Token.AsObject().GetDecimal('price');
        end;
        Doc.SelectToken('order.no', Token);
        exit(Token.AsValue().AsText() + '|' + Format(Total) + '|' + Format(Doc.Contains('order')));
    end;

    procedure SharedReference(): Integer
    var
        A: JsonObject;
        B: JsonObject;
        Token: JsonToken;
    begin
        A.Add('n', 1);
        B := A;
        B.Replace('n', 2);
        A.Get('n', Token);
        exit(Token.AsValue().AsInteger());
    end;

    procedure SharedBeforeFirstUse(): Text
    var
        A: JsonObject;
        B: JsonObject;
        Out: Text;
    begin
        B := A;
        A.Add('a', 1);
        Fill(B);
        B.WriteTo(Out);
        exit(Out);
    end;

    local procedure Fill(Target: JsonObject)
    begin
        Target.Add('b', 2);
    end;

    procedure UnassignedTokenReads(): Text
    var
        Token: JsonToken;
    begin
        if not Token.ReadFrom('{"a":[1,2]}') then
            exit('unreadable');
        exit(Format(Token.IsObject()) + '|' + Format(Token.AsObject().Contains('a')));
    end;

    procedure DuplicateKey()
    var
        A: JsonObject;
    begin
        A.Add('n', 1);
        A.Add('n', 2);
    end;
}
"#;

/// JSON types were unsupported, so any test using them went to live BC.
#[test]
fn json_objects_arrays_and_tokens_run_locally() {
    let call = |proc: &str| run(&[("/ws/Json.al", JSON_PROBE)], "Json Probe", proc, vec![]);
    assert_eq!(
        ok(call("BuildAndWrite")),
        Value::Text(
            r#"{"name":"Ann","balance":12.5,"vip":true,"address":{"city":"Oslo","zip":"0150"},"lines":[1,"two"]}"#
                .into()
        )
    );
    assert_eq!(
        ok(call("ReadAndNavigate")),
        Value::Text("SO1|12.5|Yes".into())
    );
    assert_eq!(ok(call("SharedReference")), Value::Integer(2));
    // JSON values are references even before first use, and a by-value
    // parameter passes the reference.
    assert_eq!(
        ok(call("SharedBeforeFirstUse")),
        Value::Text(r#"{"a":1,"b":2}"#.into())
    );
    assert_eq!(
        ok(call("UnassignedTokenReads")),
        Value::Text("Yes|Yes".into())
    );
    let duplicate = error_message(call("DuplicateKey"));
    assert!(
        duplicate.contains("The JSON object already contains the key 'n'."),
        "{duplicate}"
    );
}

/// A subscriber codeunit with globals failed as a stateful codeunit. BC
/// runs an automatic subscriber on a new instance each time the event is
/// raised, so its globals start afresh on every call.
#[test]
fn subscriber_codeunits_with_globals_run_on_a_fresh_instance() {
    let publisher = r#"codeunit 50198 Ticker
{
    procedure Tick(var Seen: Integer)
    begin
        OnTick(Seen);
    end;

    [IntegrationEvent(false, false)]
    local procedure OnTick(var Seen: Integer)
    begin
    end;
}
"#;
    let subscriber = r#"codeunit 50199 "Tick Counter"
{
    var
        Calls: Integer;

    [EventSubscriber(ObjectType::Codeunit, Codeunit::Ticker, 'OnTick', '', false, false)]
    local procedure Count(var Seen: Integer)
    begin
        Calls += 1;
        Seen := Seen * 10 + Calls;
    end;
}
"#;
    let probe = r#"codeunit 50200 "Tick Probe"
{
    procedure TickTwice(): Integer
    var
        T: Codeunit Ticker;
        Seen: Integer;
    begin
        T.Tick(Seen);
        T.Tick(Seen);
        exit(Seen);
    end;
}
"#;
    let result = run(
        &[
            ("/ws/Ticker.al", publisher),
            ("/ws/TickCounter.al", subscriber),
            ("/ws/TickProbe.al", probe),
        ],
        "Tick Probe",
        "TickTwice",
        vec![],
    );
    // Calls is 1 on both events: 0 * 10 + 1 = 1, then 1 * 10 + 1 = 11.
    assert_eq!(ok(result), Value::Integer(11));
}

/// "Each event subscriber will be run in its own codeunit instance"
/// (EventSubscriberInstance on Learn), also when an instance of the
/// subscriber's codeunit is the one raising the event. The subscriber found
/// the running instance's globals on the stack and wrote into them.
#[test]
fn a_subscriber_gets_its_own_instance_while_its_codeunit_runs() {
    let publisher = r#"codeunit 50430 "Self Ticker"
{
    procedure Tick()
    begin
        OnTick();
    end;

    [IntegrationEvent(false, false)]
    local procedure OnTick()
    begin
    end;
}
"#;
    let subscriber = r#"codeunit 50431 "Self Sub"
{
    procedure Run(): Integer
    var
        T: Codeunit "Self Ticker";
    begin
        T.Tick();
        T.Tick();
        exit(Calls);
    end;

    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Self Ticker", 'OnTick', '', false, false)]
    local procedure CountTick()
    begin
        Calls += 1;
    end;

    var
        Calls: Integer;
}
"#;
    let probe = r#"codeunit 50432 "Self Sub Probe"
{
    procedure Run(): Integer
    var
        S: Codeunit "Self Sub";
    begin
        exit(S.Run());
    end;
}
"#;
    let files = [
        ("/ws/SelfTicker.al", publisher),
        ("/ws/SelfSub.al", subscriber),
        ("/ws/SelfSubProbe.al", probe),
    ];
    assert_eq!(
        ok(run(&files, "Self Sub Probe", "Run", vec![])),
        Value::Integer(0)
    );
    // Run as the first object of the run, with no variable.
    assert_eq!(
        ok(run(&files, "Self Sub", "Run", vec![])),
        Value::Integer(0)
    );
}

const SAME_NAME_SETUP_PAGE: &str = r#"page 50300 "My Setup"
{
    SourceTable = "My Setup";

    layout
    {
        area(Content)
        {
            field(Stamp; Rec.Stamp) { }
        }
    }
}
"#;

const SAME_NAME_SETUP_TABLE: &str = r#"table 50300 "My Setup"
{
    fields
    {
        field(1; "Primary Key"; Code[10]) { }
        field(2; Stamp; Text[30]) { }
        field(3; Status; Enum "Setup Status") { }
    }
    keys
    {
        key(PK; "Primary Key") { }
    }

    trigger OnInsert()
    begin
        Stamp := 'inserted';
    end;
}
"#;

const SAME_NAME_STATUS_TABLE: &str = r#"table 50301 "Setup Status"
{
    fields
    {
        field(1; Code; Code[10]) { }
    }
    keys
    {
        key(PK; Code) { }
    }
}
"#;

const SAME_NAME_STATUS_ENUM: &str = r#"enum 50302 "Setup Status"
{
    value(0; Draft) { }
    value(1; Ready) { }
}
"#;

const SAME_NAME_HELPER_PAGE: &str = r#"page 50303 "Setup Helper"
{
    layout
    {
        area(Content)
        {
        }
    }
}
"#;

const SAME_NAME_HELPER_CODEUNIT: &str = r#"codeunit 50303 "Setup Helper"
{
    procedure Describe(): Text
    begin
        exit('helper');
    end;
}
"#;

const SAME_NAME_PROBE: &str = r#"codeunit 50304 "Same Name Probe"
{
    procedure InsertRunsTheTablesTrigger(): Text
    var
        Setup: Record "My Setup";
        Helper: Codeunit "Setup Helper";
    begin
        Setup.Init();
        Setup.Insert(true);
        Setup.FindFirst();
        exit(Setup.Stamp + '|' + Format(Setup.Status) + '|' + Helper.Describe());
    end;

    procedure EnumMembersComeFromTheEnum(): Integer
    var
        Setup: Record "My Setup";
    begin
        Setup.Status := "Setup Status"::Ready;
        exit(Setup.Status.AsInteger());
    end;
}
"#;

/// A setup table and its card page share a name, and so can a table and an
/// enum, or a page and a codeunit. The runtime found objects by name alone,
/// so whichever file was indexed first won: with the page first, every
/// record operation on the table failed.
#[test]
fn objects_are_found_by_kind_when_another_kind_shares_the_name() {
    let call = |proc: &str| {
        run(
            &[
                ("/ws/MySetup.Page.al", SAME_NAME_SETUP_PAGE),
                ("/ws/MySetup.Table.al", SAME_NAME_SETUP_TABLE),
                ("/ws/SetupStatus.Table.al", SAME_NAME_STATUS_TABLE),
                ("/ws/SetupStatus.Enum.al", SAME_NAME_STATUS_ENUM),
                ("/ws/SetupHelper.Page.al", SAME_NAME_HELPER_PAGE),
                ("/ws/SetupHelper.Codeunit.al", SAME_NAME_HELPER_CODEUNIT),
                ("/ws/SameNameProbe.al", SAME_NAME_PROBE),
            ],
            "Same Name Probe",
            proc,
            vec![],
        )
    };
    assert_eq!(
        ok(call("InsertRunsTheTablesTrigger")),
        Value::Text("inserted|Draft|helper".into())
    );
    assert_eq!(ok(call("EnumMembersComeFromTheEnum")), Value::Integer(1));
}

const BULK_PARENT_TABLE: &str = r#"table 50270 "Bulk Parent"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Status; Text[20]) { }
        field(3; Touched; Integer) { }
    }
    keys
    {
        key(PK; "No.") { }
    }

    trigger OnDelete()
    var
        Log: Codeunit "Bulk Log";
    begin
        Log.Add('OnDelete ' + "No.");
    end;

    trigger OnModify()
    var
        Log: Codeunit "Bulk Log";
    begin
        Log.Add('OnModify ' + "No." + ' ' + xRec.Status + '>' + Status);
        Touched := Touched + 1;
    end;
}
"#;

const BULK_CHILD_TABLE: &str = r#"table 50271 "Bulk Child"
{
    fields
    {
        field(1; "Entry No."; Integer) { }
        field(2; "Parent No."; Code[20]) { }
    }
    keys
    {
        key(PK; "Entry No.") { }
    }
}
"#;

const BULK_LOG_TABLE: &str = r#"table 50272 "Bulk Log Entry"
{
    fields
    {
        field(1; "Entry No."; Integer) { }
        field(2; Step; Text[100]) { }
    }
    keys
    {
        key(PK; "Entry No.") { }
    }
}
"#;

const BULK_LOG: &str = r#"codeunit 50273 "Bulk Log"
{
    procedure Add(Step: Text)
    var
        Entry: Record "Bulk Log Entry";
    begin
        Entry."Entry No." := Entry.Count() + 1;
        Entry.Step := Step;
        Entry.Insert();
    end;

    procedure Read(): Text
    var
        Entry: Record "Bulk Log Entry";
        Seen: Text;
    begin
        if Entry.FindSet() then
            repeat
                Seen += Entry.Step + '|';
            until Entry.Next() = 0;
        exit(Seen);
    end;
}
"#;

const BULK_SUBSCRIBERS: &str = r#"codeunit 50274 "Bulk Subscribers"
{
    [EventSubscriber(ObjectType::Table, Database::"Bulk Parent", 'OnBeforeDeleteEvent', '', false, false)]
    local procedure BeforeDelete(var Rec: Record "Bulk Parent"; RunTrigger: Boolean)
    var
        Log: Codeunit "Bulk Log";
    begin
        Log.Add('BeforeDelete ' + Rec."No." + ' ' + Format(RunTrigger));
    end;

    [EventSubscriber(ObjectType::Table, Database::"Bulk Parent", 'OnAfterDeleteEvent', '', false, false)]
    local procedure DeleteChildren(var Rec: Record "Bulk Parent")
    var
        Child: Record "Bulk Child";
        Log: Codeunit "Bulk Log";
    begin
        Log.Add('AfterDelete ' + Rec."No.");
        Child.SetRange("Parent No.", Rec."No.");
        Child.DeleteAll();
    end;

    [EventSubscriber(ObjectType::Table, Database::"Bulk Parent", 'OnBeforeModifyEvent', '', false, false)]
    local procedure RefuseClosing(var Rec: Record "Bulk Parent"; var xRec: Record "Bulk Parent")
    var
        Log: Codeunit "Bulk Log";
    begin
        if Rec.Status = 'Closed' then
            Error('%1 cannot be closed', Rec."No.");
        Log.Add('BeforeModify ' + Rec."No." + ' ' + xRec.Status + '>' + Rec.Status);
    end;

    [EventSubscriber(ObjectType::Table, Database::"Bulk Parent", 'OnAfterModifyEvent', '', false, false)]
    local procedure AfterModify(var Rec: Record "Bulk Parent")
    var
        Log: Codeunit "Bulk Log";
    begin
        Log.Add('AfterModify ' + Rec."No.");
    end;
}
"#;

const BULK_PROBE: &str = r#"codeunit 50275 "Bulk Probe"
{
    local procedure Seed()
    var
        Parent: Record "Bulk Parent";
        Child: Record "Bulk Child";
    begin
        Parent."No." := 'P1';
        Parent.Status := 'Open';
        Parent.Insert();
        Parent."No." := 'P2';
        Parent.Insert();
        Parent."No." := 'Q1';
        Parent.Insert();
        Child."Entry No." := 1;
        Child."Parent No." := 'P1';
        Child.Insert();
        Child."Entry No." := 2;
        Child."Parent No." := 'P2';
        Child.Insert();
        Child."Entry No." := 3;
        Child."Parent No." := 'Q1';
        Child.Insert();
    end;

    procedure DeleteAllRaisesDeleteEvents(): Text
    var
        Parent: Record "Bulk Parent";
        Child: Record "Bulk Child";
        Log: Codeunit "Bulk Log";
    begin
        Seed();
        Parent.SetRange("No.", 'P1', 'P2');
        Parent.DeleteAll();
        Parent.Reset();
        exit(Log.Read() + Format(Parent.Count()) + Format(Child.Count()));
    end;

    procedure DeleteAllTrueRunsOnDelete(): Text
    var
        Parent: Record "Bulk Parent";
        Log: Codeunit "Bulk Log";
    begin
        Seed();
        Parent.SetRange("No.", 'P1');
        Parent.DeleteAll(true);
        exit(Log.Read());
    end;

    procedure ModifyAllRaisesModifyEvents(): Text
    var
        Parent: Record "Bulk Parent";
        Log: Codeunit "Bulk Log";
    begin
        Seed();
        Parent.SetRange("No.", 'P1', 'P2');
        Parent.ModifyAll(Status, 'Held');
        Parent.Get('P2');
        exit(Log.Read() + Parent.Status + Format(Parent.Touched));
    end;

    procedure ModifyAllTrueRunsOnModify(): Text
    var
        Parent: Record "Bulk Parent";
        Log: Codeunit "Bulk Log";
    begin
        Seed();
        Parent.SetRange("No.", 'P1');
        Parent.ModifyAll(Status, 'Held', true);
        Parent.Get('P1');
        exit(Log.Read() + Parent.Status + Format(Parent.Touched));
    end;

    procedure ModifyAllGuardRefuses()
    var
        Parent: Record "Bulk Parent";
    begin
        Seed();
        Parent.ModifyAll(Status, 'Closed');
    end;
}
"#;

/// Business Central raises OnBeforeDeleteEvent and OnAfterDeleteEvent for
/// each row of a DeleteAll, and OnBeforeModifyEvent and OnAfterModifyEvent
/// for each row of a ModifyAll, and runs OnDelete or OnModify when
/// RunTrigger is true. Both removed or wrote the rows in one pass, so no
/// subscriber ran, and RunTrigger true failed.
#[test]
fn deleteall_and_modifyall_raise_the_table_events_for_each_row() {
    let call = |proc: &str| {
        run(
            &[
                ("/ws/BulkParent.al", BULK_PARENT_TABLE),
                ("/ws/BulkChild.al", BULK_CHILD_TABLE),
                ("/ws/BulkLogEntry.al", BULK_LOG_TABLE),
                ("/ws/BulkLog.al", BULK_LOG),
                ("/ws/BulkSubscribers.al", BULK_SUBSCRIBERS),
                ("/ws/BulkProbe.al", BULK_PROBE),
            ],
            "Bulk Probe",
            proc,
            vec![],
        )
    };
    assert_eq!(
        ok(call("DeleteAllRaisesDeleteEvents")),
        Value::Text(
            "BeforeDelete P1 No|AfterDelete P1|BeforeDelete P2 No|AfterDelete P2|11".into()
        )
    );
    assert_eq!(
        ok(call("DeleteAllTrueRunsOnDelete")),
        Value::Text("BeforeDelete P1 Yes|OnDelete P1|AfterDelete P1|".into())
    );
    assert_eq!(
        ok(call("ModifyAllRaisesModifyEvents")),
        Value::Text(
            "BeforeModify P1 Open>Held|AfterModify P1|BeforeModify P2 Open>Held|AfterModify P2|Held0"
                .into()
        )
    );
    assert_eq!(
        ok(call("ModifyAllTrueRunsOnModify")),
        Value::Text("BeforeModify P1 Open>Held|OnModify P1 Open>Held|AfterModify P1|Held1".into())
    );
    let refused = error_message(call("ModifyAllGuardRefuses"));
    assert!(refused.contains("P1 cannot be closed"), "{refused}");
}

const JSON_READFROM_PROBE: &str = r#"codeunit 50276 "Json ReadFrom Probe"
{
    procedure ReusedInALoop(): Text
    var
        Lines: List of [Text];
        Line: Text;
        LineObj: JsonObject;
        Arr: JsonArray;
        Out: Text;
    begin
        Lines.Add('{"n":1}');
        Lines.Add('{"n":2}');
        Lines.Add('{"n":3}');
        foreach Line in Lines do begin
            LineObj.ReadFrom(Line);
            Arr.Add(LineObj);
        end;
        Arr.WriteTo(Out);
        exit(Out);
    end;

    procedure LeavesTheParentAlone(): Text
    var
        Parent: JsonObject;
        Child: JsonObject;
        Out: Text;
    begin
        Parent.Add('child', Child);
        Child.ReadFrom('{"x":1}');
        Parent.WriteTo(Out);
        exit(Out);
    end;

    procedure TokenFromGetLeavesTheParentAlone(): Text
    var
        Parent: JsonObject;
        Token: JsonToken;
        Out: Text;
        Line: Text;
    begin
        Parent.ReadFrom('{"child":{"x":1}}');
        Parent.Get('child', Token);
        Token.ReadFrom('{"y":2}');
        Parent.WriteTo(Out);
        Token.WriteTo(Line);
        exit(Out + Line);
    end;

    procedure AnAliasSeesTheNewValue(): Text
    var
        A: JsonObject;
        B: JsonObject;
        Out: Text;
    begin
        A.Add('old', 1);
        B := A;
        A.ReadFrom('{"new":2}');
        B.WriteTo(Out);
        exit(Out);
    end;
}
"#;

/// ReadFrom wrote the parsed value into the variable's node, which a parent
/// object or array may hold, so a variable read again in a loop rewrote the
/// rows already added. Business Central disconnects the variable from its
/// tree and gives it the new value.
#[test]
fn readfrom_gives_the_variable_a_new_value_and_leaves_its_tree_alone() {
    let call = |proc: &str| {
        run(
            &[("/ws/JsonReadFrom.al", JSON_READFROM_PROBE)],
            "Json ReadFrom Probe",
            proc,
            vec![],
        )
    };
    assert_eq!(
        ok(call("ReusedInALoop")),
        Value::Text(r#"[{"n":1},{"n":2},{"n":3}]"#.into())
    );
    assert_eq!(
        ok(call("LeavesTheParentAlone")),
        Value::Text(r#"{"child":{}}"#.into())
    );
    assert_eq!(
        ok(call("TokenFromGetLeavesTheParentAlone")),
        Value::Text(r#"{"child":{"x":1}}{"y":2}"#.into())
    );
    // `B := A` shares A's reference, so B sees what A reads.
    assert_eq!(
        ok(call("AnAliasSeesTheNewValue")),
        Value::Text(r#"{"new":2}"#.into())
    );
}

const JSON_POSITION_PROBE: &str = r#"codeunit 50277 "Json Position Probe"
{
    procedure MissesAsExpressions(): Text
    var
        Obj: JsonObject;
        Arr: JsonArray;
        Token: JsonToken;
        Seen: Text;
    begin
        Obj.Add('a', 1);
        Arr.Add(1);
        if not Obj.Get('missing', Token) then
            Seen += 'get|';
        if not Obj.ReadFrom('not json') then
            Seen += 'read|';
        if not Obj.SelectToken('$.missing', Token) then
            Seen += 'select|';
        if not Obj.Add('a', 2) then
            Seen += 'add|';
        if not Obj.Replace('missing', 2) then
            Seen += 'replace|';
        if not Arr.Get(5, Token) then
            Seen += 'arrayget|';
        if not Arr.Insert(5, 2) then
            Seen += 'insert|';
        if not Arr.Set(5, 2) then
            Seen += 'set|';
        if not Arr.RemoveAt(5) then
            Seen += 'removeat|';
        if not Arr.ReadFrom('{"an":"object"}') then
            Seen += 'shape|';
        exit(Seen);
    end;

    procedure GetMiss()
    var
        Obj: JsonObject;
        Token: JsonToken;
    begin
        Obj.Add('a', 1);
        Obj.Get('missing', Token);
    end;

    procedure ReadFromBadText()
    var
        Obj: JsonObject;
    begin
        Obj.ReadFrom('not json');
    end;

    procedure SelectTokenMiss()
    var
        Obj: JsonObject;
        Token: JsonToken;
    begin
        Obj.SelectToken('$.missing', Token);
    end;

    procedure ReplaceMiss()
    var
        Obj: JsonObject;
    begin
        Obj.Replace('missing', 2);
    end;

    procedure ArrayGetMiss()
    var
        Arr: JsonArray;
        Token: JsonToken;
    begin
        Arr.Get(5, Token);
    end;

    procedure AssertErrorCatchesAGetMiss(): Text
    var
        Obj: JsonObject;
        Token: JsonToken;
    begin
        asserterror Obj.Get('missing', Token);
        exit('caught');
    end;
}
"#;

/// Business Central raises a failed Get, ReadFrom, SelectToken, Add,
/// Replace, Insert, Set or RemoveAt as a runtime error when the return
/// value is not used, and returns false when it is. The local runtime
/// returned false as a statement and raised in an expression.
#[test]
fn json_failures_raise_as_statements_and_return_false_as_expressions() {
    let call = |proc: &str| {
        run(
            &[("/ws/JsonPosition.al", JSON_POSITION_PROBE)],
            "Json Position Probe",
            proc,
            vec![],
        )
    };
    assert_eq!(
        ok(call("MissesAsExpressions")),
        Value::Text("get|read|select|add|replace|arrayget|insert|set|removeat|shape|".into())
    );
    for (proc, expected) in [
        (
            "GetMiss",
            "There is no property with the 'missing' key on the JSON object.",
        ),
        (
            "ReadFromBadText",
            "The data does not represent a valid JSON token.",
        ),
        ("SelectTokenMiss", "no token matches"),
        (
            "ReplaceMiss",
            "There is no property with the 'missing' key on the JSON object.",
        ),
        ("ArrayGetMiss", "Index out of bounds."),
    ] {
        let error = error_message(call(proc));
        assert!(error.contains(expected), "{proc}: {error}");
    }
    assert_eq!(
        ok(call("AssertErrorCatchesAGetMiss")),
        Value::Text("caught".into())
    );
}

const JSON_DEFAULT_PROBE: &str = r#"codeunit 50278 "Json Default Probe"
{
    procedure MissingKeysGiveDefaults(): Text
    var
        Obj: JsonObject;
    begin
        Obj.Add('a', 'x');
        exit('[' + Obj.GetText('missing', true) + '|' + Obj.GetCode('missing', true) + '|' +
            Format(Obj.GetInteger('missing', true)) + '|' + Format(Obj.GetBigInteger('missing', true)) + '|' +
            Format(Obj.GetDecimal('missing', true)) + '|' + Format(Obj.GetBoolean('missing', true)) + '|' +
            Obj.GetText('a', true) + ']');
    end;

    procedure MissingKeyWithoutDefault(): Text
    var
        Obj: JsonObject;
    begin
        exit(Obj.GetText('missing', false));
    end;
}
"#;

/// JsonObject's typed getters take DefaultIfNotFound (runtime 15.0): with
/// true, a missing key gives the type's default value. The local runtime
/// raised an error.
#[test]
fn json_object_getters_honour_default_if_not_found() {
    let call = |proc: &str| {
        run(
            &[("/ws/JsonDefault.al", JSON_DEFAULT_PROBE)],
            "Json Default Probe",
            proc,
            vec![],
        )
    };
    assert_eq!(
        ok(call("MissingKeysGiveDefaults")),
        Value::Text("[||0|0|0|No|x]".into())
    );
    let error = error_message(call("MissingKeyWithoutDefault"));
    assert!(
        error.contains("There is no property with the 'missing' key on the JSON object."),
        "{error}"
    );
}

const JSON_PATH_PROBE: &str = r#"codeunit 50279 "Json Path Probe"
{
    local procedure Company(var Doc: JsonObject)
    begin
        Doc.ReadFrom('{"company":{"boss":"Diana","employees":[{"id":"Marcy","salary":8.95},{"id":"John","salary":7,"bonus":1},{"id":"Diana","salary":10.95}]}}');
    end;

    procedure FilterFromTheLearnExample(): Decimal
    var
        Doc: JsonObject;
        Token: JsonToken;
        EmployeeId: Text;
    begin
        Company(Doc);
        EmployeeId := 'John';
        Doc.SelectToken('$.company.employees[?(@.id==''' + EmployeeId + ''')].salary', Token);
        exit(Token.AsValue().AsDecimal());
    end;

    procedure RecursiveDescent(): Text
    var
        Doc: JsonObject;
        Token: JsonToken;
    begin
        Doc.ReadFrom('{"a":{"b":{"c":"deep"}}}');
        if not Doc.SelectToken('$..c', Token) then
            exit('not found');
        exit(Token.AsValue().AsText());
    end;

    procedure Filters(): Text
    var
        Doc: JsonObject;
        Token: JsonToken;
        Seen: Text;
    begin
        Company(Doc);
        Doc.SelectToken('$.company.employees[?(@.salary > 8 && @.salary < 10)].id', Token);
        Seen := Token.AsValue().AsText();
        Doc.SelectToken('$.company.employees[?(@.bonus)].id', Token);
        Seen += '|' + Token.AsValue().AsText();
        Doc.SelectToken('$.company.employees[?(@.id == $.company.boss)].salary', Token);
        Seen += '|' + Format(Token.AsValue().AsDecimal());
        Doc.SelectToken('$.company.employees[?(@.id == ''Nobody'' || @.salary >= 10.95)].id', Token);
        Seen += '|' + Token.AsValue().AsText();
        Doc.SelectToken('$..employees[2].id', Token);
        Seen += '|' + Token.AsValue().AsText();
        if not Doc.SelectToken('$..id', Token) then
            Seen += '|many';
        if not Doc.SelectToken('$.company.employees[*].id', Token) then
            Seen += '|wildcard many';
        Doc.SelectToken('$.company.*[1].id', Token);
        exit(Seen + '|' + Token.AsValue().AsText());
    end;

    procedure SeveralMatchesAsAStatement()
    var
        Doc: JsonObject;
        Token: JsonToken;
    begin
        Company(Doc);
        Doc.SelectToken('$..id', Token);
    end;

    procedure UnsupportedStep(): Text
    var
        Doc: JsonObject;
        Token: JsonToken;
    begin
        Company(Doc);
        if not Doc.SelectToken('$.company.employees[0:2]', Token) then
            exit('not found');
        exit('found');
    end;
}
"#;

/// SelectToken read only member and index steps: a filter failed as
/// "not an array index" and `..` found nothing. Business Central selects
/// with filters and recursive descent, and fails unless exactly one token
/// matches.
#[test]
fn selecttoken_follows_filters_and_recursive_descent() {
    let call = |proc: &str| {
        run(
            &[("/ws/JsonPath.al", JSON_PATH_PROBE)],
            "Json Path Probe",
            proc,
            vec![],
        )
    };
    assert_eq!(
        ok(call("FilterFromTheLearnExample")),
        Value::Decimal(dec!(7))
    );
    assert_eq!(ok(call("RecursiveDescent")), Value::Text("deep".into()));
    assert_eq!(
        ok(call("Filters")),
        Value::Text("Marcy|John|10.95|Diana|Diana|many|wildcard many|John".into())
    );
    let several = error_message(call("SeveralMatchesAsAStatement"));
    assert!(several.contains("matches 3 tokens"), "{several}");
    let unsupported = error_message(call("UnsupportedStep"));
    assert!(
        unsupported.contains("'[0:2]'") && unsupported.contains("not supported"),
        "{unsupported}"
    );
}

const TABLE_PUBLISHER: &str = r#"table 50280 "Table Pub"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Note; Text[50]) { }
    }
    keys
    {
        key(PK; "No.") { }
    }

    procedure Stamp()
    begin
        OnStamp(5);
    end;

    [IntegrationEvent(true, false)]
    local procedure OnStamp(Times: Integer)
    begin
    end;
}
"#;

const TABLE_PUBLISHER_SUBSCRIBER: &str = r#"codeunit 50281 "Table Pub Sub"
{
    [EventSubscriber(ObjectType::Table, Database::"Table Pub", 'OnStamp', '', false, false)]
    local procedure OnStampSub(var Sender: Record "Table Pub"; Times: Integer)
    begin
        Sender.Note := 'stamped ' + Sender."No." + ' ' + Format(Times);
    end;
}
"#;

const TABLE_PUBLISHER_PROBE: &str = r#"codeunit 50282 "Table Pub Probe"
{
    procedure StampRunsTheSubscriber(): Text
    var
        Pub: Record "Table Pub";
    begin
        Pub."No." := 'P1';
        Pub.Insert();
        Pub.Stamp();
        exit(Pub.Note);
    end;
}
"#;

/// An event a table procedure publishes with IncludeSender passes the
/// record as `Sender`. The subscriber failed as declaring a parameter the
/// event does not publish.
#[test]
fn table_publisher_passes_its_record_as_sender() {
    let result = run(
        &[
            ("/ws/TablePub.al", TABLE_PUBLISHER),
            ("/ws/TablePubSub.al", TABLE_PUBLISHER_SUBSCRIBER),
            ("/ws/TablePubProbe.al", TABLE_PUBLISHER_PROBE),
        ],
        "Table Pub Probe",
        "StampRunsTheSubscriber",
        vec![],
    );
    assert_eq!(ok(result), Value::Text("stamped P1 5".into()));
}

const CODEUNIT_PUBLISHER_SENDER: &str = r#"codeunit 50444 "Sender Pub"
{
    var
        Counter: Integer;

    procedure Post()
    begin
        Counter := 7;
        OnPost();
    end;

    procedure PostAndRead(): Integer
    begin
        Post();
        exit(Counter);
    end;

    procedure GetCounter(): Integer
    begin
        exit(Counter);
    end;

    procedure SetCounter(Value: Integer)
    begin
        Counter := Value;
    end;

    [IntegrationEvent(true, false)]
    local procedure OnPost()
    begin
    end;
}

codeunit 50445 "Sender Sub"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Sender Pub", 'OnPost', '', false, false)]
    local procedure OnPostSub(sender: Codeunit "Sender Pub")
    begin
        if sender.GetCounter() <> 7 then
            Error('sender counter %1', sender.GetCounter());
        sender.SetCounter(sender.GetCounter() + 1);
    end;
}

codeunit 50446 "Sender Probe"
{
    procedure ThroughVariable(): Integer
    var
        Pub: Codeunit "Sender Pub";
    begin
        Pub.Post();
        exit(Pub.GetCounter());
    end;
}
"#;

/// With IncludeSender, a codeunit publisher's `sender` is the instance that
/// raised the event, so a subscriber reads and changes its globals. The
/// sender was a new instance, whose `Counter` read 0.
#[test]
fn a_codeunit_publishers_sender_is_the_running_instance() {
    let files = [("/ws/SenderPub.al", CODEUNIT_PUBLISHER_SENDER)];
    assert_eq!(
        ok(run(&files, "Sender Probe", "ThroughVariable", vec![])),
        Value::Integer(8)
    );
    assert_eq!(
        ok(run(&files, "Sender Pub", "PostAndRead", vec![])),
        Value::Integer(8)
    );
}

const KEYWORD_NAMED_VARIABLES: &str = r#"table 50283 "Keyword Named"
{
    fields
    {
        field(1; Code; Code[20]) { }
        field(2; Description; Text[50]) { }
        field(3; Value; Text[50])
        {
            trigger OnValidate()
            begin
                Description := Code + '=' + Value;
            end;
        }
    }
    keys
    {
        key(PK; Code) { }
    }
}

enum 50285 "Keyword Kind"
{
    value(0; First) { }
    value(1; Second) { }
}

codeunit 50284 "Keyword Probe"
{
    procedure Reads(): Text
    var
        Value: Text;
        Code: Code[10];
        Text: Text;
        Date: Date;
        Time: Time;
        Version: Integer;
        File: Text;
        Page: Integer;
        Report: TextBuilder;
    begin
        Value := 'abc';
        Code := Value;
        Text := Value + Code;
        Date := 20240101D;
        Time := 120000T;
        Report.Append(Value);
        Version := Report.Length + StrLen(Code);
        File := Value.ToUpper();
        Page := Version * 2;
        exit(Text + '|' + Format(Date, 0, 9) + '|' + Format(Time, 0, 9) + '|' + Format(Version) + '|' + File + '|' + Format(Page));
    end;

    procedure Parameters(Value: Text; var Code: Code[10]): Text
    begin
        Code := CopyStr(Value, 1, 2);
        Append(Value);
        exit(Value + '|' + Code);
    end;

    procedure PassesVar(): Text
    var
        Code: Code[10];
    begin
        exit(Parameters('xyz', Code) + '|' + Code);
    end;

    local procedure Append(var Value: Text)
    begin
        Value += '!';
    end;

    procedure BuiltinsStillWork(): Integer
    var
        Keyed: Record "Keyword Named";
    begin
        Keyed.Code := 'K1';
        Keyed.Validate(Value, 'v1');
        if Keyed.Description <> 'K1=v1' then
            Error('bare field names read %1', Keyed.Description);
        exit(Enum::"Keyword Kind"::Second.AsInteger() + Enum::"Keyword Kind".FromInteger(1).AsInteger());
    end;
}
"#;

/// A variable, parameter or field named `Value`, `Code`, `Text`, `Date`,
/// `Time`, `Version`, `File`, `Page` or `Report` parses as an object or type
/// keyword node. Every read failed with `unsupported expression kind`.
/// `Report.Length` also calls a method without its parentheses.
#[test]
fn variables_named_after_keywords_read_and_write() {
    let call = |proc: &str| {
        run(
            &[("/ws/Keyword.al", KEYWORD_NAMED_VARIABLES)],
            "Keyword Probe",
            proc,
            vec![],
        )
    };
    assert_eq!(
        ok(call("Reads")),
        Value::Text("abcABC|2024-01-01|12:00:00|6|ABC|12".into())
    );
    assert_eq!(ok(call("PassesVar")), Value::Text("xyz!|XY|XY".into()));
    assert_eq!(ok(call("BuiltinsStillWork")), Value::Integer(2));
}

const DROPPED_PARENTHESES: &str = r#"table 50448 "Dropped Parens"
{
    fields
    {
        field(1; Code; Code[20]) { }
        field(2; Note; Text[50]) { }
    }
    keys
    {
        key(PK; Code) { }
    }

    procedure Stamp()
    begin
        Note := 'stamped';
    end;
}

codeunit 50449 "Dropped Parens Probe"
{
    procedure InsertStatement(): Integer
    var
        R: Record "Dropped Parens";
    begin
        R.Code := 'A';
        R.Insert;
        R.Reset;
        exit(R.Count());
    end;

    procedure FindFirstCondition(): Text
    var
        R: Record "Dropped Parens";
    begin
        R.Code := 'A';
        R.Insert();
        R.Code := '';
        if R.FindFirst then
            exit('found ' + R.Code);
        exit('none');
    end;

    procedure CountInExit(): Integer
    var
        R: Record "Dropped Parens";
    begin
        R.Code := 'Q';
        R.Insert();
        R.Code := 'R';
        R.Insert();
        exit(R.Count);
    end;

    procedure TableProcedure(): Text
    var
        R: Record "Dropped Parens";
    begin
        R.Stamp;
        exit(R.Note);
    end;

    procedure DuplicateInsertStatementRaises(): Text
    var
        R: Record "Dropped Parens";
    begin
        R.Code := 'A';
        R.Insert;
        asserterror R.Insert;
        exit('raised');
    end;
}
"#;

/// A record method or table procedure written without parentheses runs, as
/// AL compiles it (CodeCop AA0008 warns about the form). It was read as a
/// field and failed with "field 'Insert' is not declared".
#[test]
fn record_methods_without_parentheses_run() {
    let call = |proc: &str| {
        ok(run(
            &[("/ws/DroppedParens.al", DROPPED_PARENTHESES)],
            "Dropped Parens Probe",
            proc,
            vec![],
        ))
    };
    assert_eq!(call("InsertStatement"), Value::Integer(1));
    assert_eq!(call("FindFirstCondition"), Value::Text("found A".into()));
    assert_eq!(call("CountInExit"), Value::Integer(2));
    assert_eq!(call("TableProcedure"), Value::Text("stamped".into()));
    assert_eq!(
        call("DuplicateInsertStatementRaises"),
        Value::Text("raised".into())
    );
}

const KEYWORD_NAMED_INDEXES: &str = r#"codeunit 50450 "Keyword Indexes"
{
    procedure Indexes(): Text
    var
        Page: Text;
        Code: Code[10];
        Value: array[3] of Integer;
        Letter: Text;
    begin
        Page := 'abc';
        Page[1] := 'x';
        Code := 'AB';
        Letter := Code[2];
        Value[2] := 5;
        exit(Page + '|' + Format(Letter) + '|' + Format(Value[2]));
    end;
}
"#;

/// A variable named after an object or type keyword can be indexed. The
/// grammar gives its name as `object_keyword` or `type_keyword`, which the
/// index read and write did not accept.
#[test]
fn variables_named_after_keywords_can_be_indexed() {
    let result = run(
        &[("/ws/KeywordIndexes.al", KEYWORD_NAMED_INDEXES)],
        "Keyword Indexes",
        "Indexes",
        vec![],
    );
    assert_eq!(ok(result), Value::Text("xbc|B|5".into()));
}

const QUOTED_LOOP_VARIABLES: &str = r#"codeunit 50291 "Quoted Loop"
{
    procedure QuotedLoop(): Text
    var
        "My Index": Integer;
        T: Text;
    begin
        for "My Index" := 1 to 3 do
            T += Format("My Index");
        exit(T);
    end;

    procedure QuotedDownto(): Text
    var
        "I": Integer;
        T: Text;
    begin
        for "I" := 3 downto 1 do
            T += Format("I");
        exit(T);
    end;

    procedure KeywordNamed(): Integer
    var
        Value: Integer;
        Sum: Integer;
    begin
        for Value := 1 to 2 do
            Sum += Value;
        exit(Sum);
    end;
}
"#;

/// A quoted name and a name that is also a keyword can be the `for` loop
/// variable, as they can be the `foreach` variable.
#[test]
fn a_quoted_name_can_be_the_for_loop_variable() {
    let call = |proc: &str| {
        run(
            &[("/ws/QuotedLoop.al", QUOTED_LOOP_VARIABLES)],
            "Quoted Loop",
            proc,
            vec![],
        )
    };
    assert_eq!(ok(call("QuotedLoop")), Value::Text("123".into()));
    assert_eq!(ok(call("QuotedDownto")), Value::Text("321".into()));
    assert_eq!(ok(call("KeywordNamed")), Value::Integer(3));
}

const SIGNED_CASE_LABELS: &str = r#"codeunit 50286 "Signed Labels"
{
    procedure ByInteger(X: Integer): Integer
    var
        Limit: Integer;
    begin
        Limit := 7;
        case X of
            -1:
                exit(1);
            -2, 2:
                exit(2);
            -Limit:
                exit(7);
            else
                exit(0);
        end;
    end;

    procedure ByDecimal(D: Decimal): Integer
    begin
        case D of
            -2.5:
                exit(1);
            2.5:
                exit(2);
        end;
        exit(0);
    end;
}
"#;

/// A case label with a leading minus is one `signed_case_label` node,
/// which `eval_expr` rejected as an unsupported expression kind.
#[test]
fn case_labels_with_a_leading_minus_match() {
    let call = |proc: &str, arg: Value| {
        run(
            &[("/ws/Signed.al", SIGNED_CASE_LABELS)],
            "Signed Labels",
            proc,
            vec![arg],
        )
    };
    assert_eq!(ok(call("ByInteger", Value::Integer(-1))), Value::Integer(1));
    assert_eq!(ok(call("ByInteger", Value::Integer(-2))), Value::Integer(2));
    assert_eq!(ok(call("ByInteger", Value::Integer(2))), Value::Integer(2));
    assert_eq!(ok(call("ByInteger", Value::Integer(-7))), Value::Integer(7));
    assert_eq!(ok(call("ByInteger", Value::Integer(1))), Value::Integer(0));
    assert_eq!(
        ok(call("ByDecimal", Value::Decimal(dec!(-2.5)))),
        Value::Integer(1)
    );
    assert_eq!(
        ok(call("ByDecimal", Value::Decimal(dec!(2.5)))),
        Value::Integer(2)
    );
    assert_eq!(
        ok(call("ByDecimal", Value::Decimal(dec!(-1.5)))),
        Value::Integer(0)
    );
}

const SIGNED_CASE_RANGES: &str = r#"codeunit 50434 "Signed Ranges"
{
    procedure ByRange(X: Integer): Integer
    begin
        case X of
            -5..-3:
                exit(1);
            - 2:
                exit(2);
            -10..- 8:
                exit(3);
            0..-1:
                exit(4);
            else
                exit(0);
        end;
    end;
}
"#;

/// The grammar reads a signed case label as one token, so `-5..-3:` is four
/// tokens: the label `-5`, `..`, a minus and `3`. Before grammar a108400 it
/// read `-5..` as one token. A label may have a space after its minus
/// (`- 2:`).
#[test]
fn negative_range_labels_and_a_spaced_minus_match() {
    let call = |x: i64| {
        ok(run(
            &[("/ws/SignedRanges.al", SIGNED_CASE_RANGES)],
            "Signed Ranges",
            "ByRange",
            vec![Value::Integer(x)],
        ))
    };
    for (x, arm) in [
        (-5, 1),
        (-4, 1),
        (-3, 1),
        (-2, 2),
        (-10, 3),
        (-8, 3),
        (-6, 0),
        (-11, 0),
        (-1, 0),
        (0, 0),
    ] {
        assert_eq!(call(x), Value::Integer(arm), "case {x}");
    }
}

const QUOTED_VARIABLE_NAMES: &str = r#"codeunit 50447 "Quoted Names"
{
    procedure ByLocal(X: Integer): Integer
    var
        "My Limit": Integer;
    begin
        "My Limit" := 4;
        case X of
            -"My Limit":
                exit(1);
            "My Limit":
                exit(2);
        end;
        exit(-"My Limit" * 10);
    end;

    procedure ByParameter("Line No.": Integer): Integer
    begin
        exit("Line No." + 1);
    end;
}
"#;

/// A quoted variable or parameter name reads its value, also as a case
/// label with a leading minus. The read looked the name up with its quotes
/// and failed with `unbound identifier`.
#[test]
fn quoted_variable_names_read_their_value() {
    let call = |proc: &str, arg: i64| {
        ok(run(
            &[("/ws/Quoted.al", QUOTED_VARIABLE_NAMES)],
            "Quoted Names",
            proc,
            vec![Value::Integer(arg)],
        ))
    };
    assert_eq!(call("ByLocal", -4), Value::Integer(1));
    assert_eq!(call("ByLocal", 4), Value::Integer(2));
    assert_eq!(call("ByLocal", 0), Value::Integer(-40));
    assert_eq!(call("ByParameter", 10000), Value::Integer(10001));
}

const ID_BOUND_PUBLISHER: &str = r#"codeunit 50287 "Id Publisher"
{
    procedure Raise(): Integer
    var
        Total: Integer;
    begin
        OnRaise(Total);
        exit(Total);
    end;

    [IntegrationEvent(false, false)]
    local procedure OnRaise(var Total: Integer)
    begin
    end;
}

table 50288 "Id Table"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Note; Text[50]) { }
    }
    keys
    {
        key(PK; "No.") { }
    }
}

codeunit 50289 "Id Subscribers"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Id Publisher", 'OnRaise', '', false, false)]
    local procedure AddOne(var Total: Integer)
    begin
        Total += 1;
    end;

    [EventSubscriber(ObjectType::Codeunit, 50287, 'OnRaise', '', false, false)]
    local procedure AddTen(var Total: Integer)
    begin
        Total += 10;
    end;

    [EventSubscriber(ObjectType::Table, 50288, 'OnBeforeInsertEvent', '', false, false)]
    local procedure StampInsert(var Rec: Record "Id Table")
    begin
        Rec.Note := 'by id';
    end;
}

codeunit 50290 "Id Probe"
{
    procedure Inserts(): Text
    var
        Row: Record "Id Table";
    begin
        Row."No." := 'R1';
        Row.Insert();
        Row.Get('R1');
        exit(Row.Note);
    end;
}
"#;

/// An EventSubscriber may name its publisher by a bare object ID. Only the
/// `Codeunit::Name` form was bound, so the ID subscriber never ran.
#[test]
fn subscribers_bound_by_object_id_run() {
    let files = [("/ws/IdEvents.al", ID_BOUND_PUBLISHER)];
    assert_eq!(
        ok(run(&files, "Id Publisher", "Raise", vec![])),
        Value::Integer(11)
    );
    assert_eq!(
        ok(run(&files, "Id Probe", "Inserts", vec![])),
        Value::Text("by id".into())
    );
}

const OVERLOADED_PROCEDURES: &str = r#"codeunit 50440 "Overloads"
{
    procedure Helper(A: Integer): Text
    begin
        exit('int');
    end;

    procedure Helper(A: Text): Text
    begin
        exit('text');
    end;

    procedure Other(): Text
    begin
        exit('none');
    end;

    procedure Other(A: Integer): Text
    begin
        exit('one');
    end;

    procedure Amount(A: Decimal): Text
    begin
        exit('decimal');
    end;

    procedure Amount(A: Integer): Text
    begin
        exit('integer');
    end;

    procedure Calls(): Text
    begin
        exit(Helper(1) + '|' + Helper('x') + '|' + Other() + '|' + Other(5) + '|' + Amount(1) + '|' + Amount(1.5));
    end;

    procedure NoMatch(): Text
    begin
        exit(Helper(true));
    end;
}

codeunit 50441 "Overloads Reversed"
{
    procedure Helper(A: Text): Text
    begin
        exit('text');
    end;

    procedure Helper(A: Integer): Text
    begin
        exit('int');
    end;

    procedure Other(A: Integer): Text
    begin
        exit('one');
    end;

    procedure Other(): Text
    begin
        exit('none');
    end;

    procedure Calls(): Text
    begin
        exit(Helper(1) + '|' + Helper('x') + '|' + Other() + '|' + Other(5));
    end;
}

table 50442 "Overload Table"
{
    fields
    {
        field(1; "No."; Code[20]) { }
    }
    keys
    {
        key(PK; "No.") { }
    }

    procedure Describe(A: Integer): Text
    begin
        exit('int');
    end;

    procedure Describe(A: Text): Text
    begin
        exit('text');
    end;

    procedure Kind(A: Text): Text
    begin
        exit('text');
    end;

    procedure Kind(A: Integer): Text
    begin
        exit('int');
    end;
}

codeunit 50443 "Overload Probe"
{
    procedure ThroughVariables(): Text
    var
        Cu: Codeunit "Overloads";
        Reversed: Codeunit "Overloads Reversed";
    begin
        exit(Cu.Helper(1) + '|' + Reversed.Helper(1) + '|' + Cu.Other() + '|' + Reversed.Other());
    end;

    procedure TableProcedures(): Text
    var
        R: Record "Overload Table";
    begin
        exit(R.Describe(1) + '|' + R.Describe('x') + '|' + R.Kind(1) + '|' + R.Kind('x'));
    end;
}
"#;

/// A call to an overloaded procedure runs the declaration whose parameters
/// take its arguments, in either order of declaration. The codeunit lookup
/// always ran the last declaration of the name, and the table lookup the
/// first, so the other overload failed its type or count check.
#[test]
fn overloaded_procedures_run_the_declaration_that_takes_the_arguments() {
    let files = [("/ws/Overloads.al", OVERLOADED_PROCEDURES)];
    assert_eq!(
        ok(run(&files, "Overloads", "Calls", vec![])),
        Value::Text("int|text|none|one|integer|decimal".into())
    );
    assert_eq!(
        ok(run(&files, "Overloads Reversed", "Calls", vec![])),
        Value::Text("int|text|none|one".into())
    );
    assert_eq!(
        ok(run(&files, "Overload Probe", "ThroughVariables", vec![])),
        Value::Text("int|int|none|none".into())
    );
    assert_eq!(
        ok(run(&files, "Overload Probe", "TableProcedures", vec![])),
        Value::Text("int|text|int|text".into())
    );
    let message = error_message(run(&files, "Overloads", "NoMatch", vec![]));
    assert!(
        message.contains("a call no overload of 'Helper' takes"),
        "got: {message}"
    );
}

const KEPT_MEMBER: &str = r#"table 50420 "Kept Member"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Name; Text[50])
        {
            trigger OnValidate()
            begin
                if not HideDialog then
                    Error('dialog shown');
            end;
        }
        field(3; Stamp; Text[10]) { }
    }
    keys
    {
        key(PK; "No.") { }
    }

    var
        Strict: Boolean;
        HideDialog: Boolean;
        Inserted: Integer;
        Deleted: Integer;

    trigger OnInsert()
    begin
        if Strict then
            Error('strict insert');
        Inserted += 1;
    end;

    trigger OnModify()
    begin
        if Strict then
            Error('strict modify');
        Stamp := 'S';
    end;

    trigger OnDelete()
    var
        Log: Record "Kept Log";
    begin
        if Strict then
            Error('strict delete');
        Deleted += 1;
        Log."Entry No." := Log.Count() + 1;
        Log.Deleted := Deleted;
        Log.Insert();
    end;

    procedure SetStrict()
    begin
        Strict := true;
    end;

    procedure SetHideDialog(Hide: Boolean)
    begin
        HideDialog := Hide;
    end;

    procedure InsertedCount(): Integer
    begin
        exit(Inserted);
    end;

    procedure StrictAfterReset(): Boolean
    begin
        Strict := true;
        Reset();
        exit(Strict);
    end;
}
"#;

const KEPT_LOG: &str = r#"table 50422 "Kept Log"
{
    fields
    {
        field(1; "Entry No."; Integer) { }
        field(2; Deleted; Integer) { }
    }
    keys
    {
        key(PK; "Entry No.") { }
    }
}
"#;

const KEPT_PROBE: &str = r#"codeunit 50421 "Kept Probe"
{
    procedure HideDialogReachesOnValidate(): Text
    var
        Member: Record "Kept Member";
    begin
        Member.SetHideDialog(true);
        Member.Validate(Name, 'x');
        exit(Member.Name);
    end;

    procedure StrictReachesOnInsert(): Text
    var
        Member: Record "Kept Member";
    begin
        Member."No." := 'A';
        Member.SetStrict();
        asserterror Member.Insert(true);
        exit(GetLastErrorText());
    end;

    procedure TriggerStateIsKept(): Integer
    var
        Member: Record "Kept Member";
    begin
        Member."No." := 'A';
        Member.Insert(true);
        Member."No." := 'B';
        Member.Insert(true);
        exit(Member.InsertedCount());
    end;

    procedure EachVariableHasItsOwn(): Integer
    var
        Strict: Record "Kept Member";
        Plain: Record "Kept Member";
    begin
        Strict.SetStrict();
        Plain."No." := 'A';
        Plain.Insert(true);
        exit(10 * Plain.InsertedCount() + Strict.InsertedCount());
    end;

    procedure ResetClearsThem(): Integer
    var
        Member: Record "Kept Member";
    begin
        Member."No." := 'A';
        Member.Insert(true);
        Member.SetStrict();
        Member.Reset();
        Member."No." := 'B';
        Member.Insert(true);
        exit(Member.InsertedCount());
    end;

    procedure ResetInTableCodeClearsThem(): Boolean
    var
        Member: Record "Kept Member";
    begin
        exit(Member.StrictAfterReset());
    end;

    procedure ModifyAllStartsThemFresh(): Text
    var
        Member: Record "Kept Member";
    begin
        Member."No." := 'A';
        Member.Insert();
        Member.SetStrict();
        Member.ModifyAll(Name, 'y', true);
        Member.Get('A');
        exit(Member.Name + Member.Stamp);
    end;

    procedure DeleteAllSharesOneFreshCopy(): Text
    var
        Member: Record "Kept Member";
        Log: Record "Kept Log";
        Seen: Text;
    begin
        Member."No." := 'A';
        Member.Insert();
        Member."No." := 'B';
        Member.Insert();
        Member.SetStrict();
        Member.DeleteAll(true);
        if Log.FindSet() then
            repeat
                Seen += Format(Log.Deleted);
            until Log.Next() = 0;
        Member."No." := 'C';
        asserterror Member.Insert(true);
        exit(Seen + '|' + GetLastErrorText());
    end;
}
"#;

/// Business Central keeps a table's global variables with the record
/// variable, so a setter such as `SetHideValidationDialog` reaches a trigger
/// that runs later. Each call used to start them fresh. Record.Reset clears
/// them, and ModifyAll and DeleteAll run their triggers on a copy whose
/// globals start at their defaults.
#[test]
fn table_globals_are_kept_with_the_record_variable() {
    let call = |proc: &str| {
        ok(run(
            &[
                ("/ws/KeptMember.al", KEPT_MEMBER),
                ("/ws/KeptLog.al", KEPT_LOG),
                ("/ws/KeptProbe.al", KEPT_PROBE),
            ],
            "Kept Probe",
            proc,
            vec![],
        ))
    };
    assert_eq!(call("HideDialogReachesOnValidate"), Value::Text("x".into()));
    assert_eq!(
        call("StrictReachesOnInsert"),
        Value::Text("strict insert".into())
    );
    assert_eq!(call("TriggerStateIsKept"), Value::Integer(2));
    assert_eq!(call("EachVariableHasItsOwn"), Value::Integer(10));
    assert_eq!(call("ResetClearsThem"), Value::Integer(1));
    assert_eq!(call("ResetInTableCodeClearsThem"), Value::Boolean(false));
    assert_eq!(call("ModifyAllStartsThemFresh"), Value::Text("yS".into()));
    // One copy with fresh globals for the whole DeleteAll, and the record
    // keeps its own afterwards.
    assert_eq!(
        call("DeleteAllSharesOneFreshCopy"),
        Value::Text("12|strict insert".into())
    );
}

const CLEAR_COUNTER: &str = r#"codeunit 50424 "Clear Counter"
{
    procedure Bump()
    begin
        Count += 1;
    end;

    procedure Get(): Integer
    begin
        exit(Count);
    end;

    var
        Count: Integer;
}
"#;

const CLEAR_PROBE: &str = r#"codeunit 50425 "Clear Probe"
{
    procedure ClearsScalars(): Text
    var
        N: Integer;
        D: Decimal;
        T: Text;
        C: Code[10];
        B: Boolean;
        G: Guid;
    begin
        N := 5;
        D := 1.5;
        T := 'x';
        C := 'Y';
        B := true;
        G := CreateGuid();
        Clear(N);
        Clear(D);
        Clear(T);
        Clear(C);
        Clear(B);
        Clear(G);
        if N <> 0 then
            exit('N');
        if D <> 0 then
            exit('D');
        if T <> '' then
            exit('T');
        if C <> '' then
            exit('C');
        if B then
            exit('B');
        if not IsNullGuid(G) then
            exit('G');
        exit('cleared');
    end;

    procedure ClearsCodeunitInstance(): Integer
    var
        C: Codeunit "Clear Counter";
        D: Codeunit "Clear Counter";
    begin
        C.Bump();
        C.Bump();
        D := C;
        Clear(C);
        C.Bump();
        exit(10 * C.Get() + D.Get());
    end;

    procedure KeepsTheVariableStorageQueue(): Integer
    var
        LibraryVariableStorage: Codeunit "Library - Variable Storage";
        N: Integer;
    begin
        LibraryVariableStorage.Enqueue(7);
        N := 5;
        Clear(N);
        exit(LibraryVariableStorage.DequeueInteger() + N);
    end;

    procedure ClearsARecord(): Integer
    var
        Member: Record "Kept Member";
    begin
        Member."No." := 'A';
        Member.Insert();
        Member.SetRange("No.", 'Z');
        Member.SetStrict();
        Clear(Member);
        if Member."No." <> '' then
            exit(-1);
        Member."No." := 'B';
        Member.Insert(true);
        exit(Member.Count());
    end;

    procedure ClearsAField(): Text
    var
        Member: Record "Kept Member";
    begin
        Member.Stamp := 'S';
        Clear(Member.Stamp);
        exit('[' + Member.Stamp + ']');
    end;

    procedure EvaluatesAField(): Text
    var
        Member: Record "Kept Member";
    begin
        Evaluate(Member.Stamp, 'abc');
        exit(Member.Stamp);
    end;

    procedure OwnProcedureNamedLikeAStub(): Text
    begin
        exit(AreEqual());
    end;

    local procedure AreEqual(): Text
    begin
        exit('own');
    end;
}
"#;

/// `Clear(X)` resolved to the Library - Variable Storage stub's `Clear`: it
/// reset nothing and emptied the test's variable storage queue. It now resets
/// the variable to its type's default, and a stub catalog answers only a call
/// on its own codeunit.
#[test]
fn clear_resets_the_variable_to_its_default() {
    let call = |proc: &str| {
        ok(run(
            &[
                ("/ws/KeptMember.al", KEPT_MEMBER),
                ("/ws/KeptLog.al", KEPT_LOG),
                ("/ws/ClearCounter.al", CLEAR_COUNTER),
                ("/ws/ClearProbe.al", CLEAR_PROBE),
            ],
            "Clear Probe",
            proc,
            vec![],
        ))
    };
    assert_eq!(call("ClearsScalars"), Value::Text("cleared".into()));
    // "Only the reference to the codeunit is deleted": C gets a new instance
    // (1) and D keeps the old one (2).
    assert_eq!(call("ClearsCodeunitInstance"), Value::Integer(12));
    assert_eq!(call("KeepsTheVariableStorageQueue"), Value::Integer(7));
    // Fields, filters and the table's globals go, the rows stay.
    assert_eq!(call("ClearsARecord"), Value::Integer(2));
    // A record field passed to a `var` parameter takes the value back.
    assert_eq!(call("ClearsAField"), Value::Text("[]".into()));
    assert_eq!(call("EvaluatesAField"), Value::Text("abc".into()));
    assert_eq!(
        call("OwnProcedureNamedLikeAStub"),
        Value::Text("own".into())
    );
}

const VAR_ELEMENT_PROBE: &str = r#"codeunit 50956 "Var Element Probe"
{
    procedure ClearElement(): Integer
    var
        Amounts: array[3] of Integer;
    begin
        Amounts[2] := 5;
        Clear(Amounts[2]);
        exit(Amounts[2]);
    end;

    procedure EvaluateElement(): Integer
    var
        Amounts: array[3] of Integer;
    begin
        Evaluate(Amounts[1], '7');
        exit(Amounts[1]);
    end;

    procedure BumpElement(): Integer
    var
        Amounts: array[3] of Integer;
        I: Integer;
    begin
        I := 3;
        Bump(Amounts[1]);
        Bump(Amounts[I]);
        Bump(Amounts[I]);
        exit(10 * Amounts[1] + Amounts[3]);
    end;

    procedure BumpQuotedName(): Integer
    var
        "Line Count": Integer;
    begin
        Bump("Line Count");
        exit("Line Count");
    end;

    local procedure Bump(var N: Integer)
    begin
        N += 1;
    end;
}
"#;

/// An array element passed to a `var` parameter of `Clear`, `Evaluate` or a
/// workspace procedure takes the value back through the path `A[i] := value`
/// uses, and so does a quoted variable name with a space in it. The write
/// back skipped both and they kept their old values.
#[test]
fn an_array_element_passed_to_a_var_parameter_takes_the_value_back() {
    let call = |proc: &str| {
        ok(run(
            &[("/ws/VarElementProbe.al", VAR_ELEMENT_PROBE)],
            "Var Element Probe",
            proc,
            vec![],
        ))
    };
    assert_eq!(call("ClearElement"), Value::Integer(0));
    assert_eq!(call("EvaluateElement"), Value::Integer(7));
    assert_eq!(call("BumpElement"), Value::Integer(12));
    assert_eq!(call("BumpQuotedName"), Value::Integer(1));
}

const CALLBACK_MEMBER: &str = r#"table 50957 "Callback Member"
{
    fields
    {
        field(1; "No."; Code[20]) { }
    }
    keys
    {
        key(PK; "No.") { }
    }

    var
        Strict: Boolean;

    trigger OnInsert()
    var
        Other: Record "Callback Member";
    begin
        Other.MarkStrict(Rec);
        if Strict then
            Error('strict via other');
    end;

    procedure MarkStrict(var Target: Record "Callback Member")
    begin
        Target.SetStrict();
    end;

    procedure SetStrict()
    begin
        Strict := true;
    end;

    procedure IsStrict(): Boolean
    begin
        exit(Strict);
    end;

    procedure AskOther(): Boolean
    var
        Other: Record "Callback Member";
    begin
        exit(Other.ReadOther(Rec));
    end;

    procedure ReadOther(var Target: Record "Callback Member"): Boolean
    begin
        exit(Target.IsStrict());
    end;
}
"#;

const CALLBACK_PROBE: &str = r#"codeunit 50958 "Callback Probe"
{
    procedure CallBackThroughOther(): Text
    var
        M: Record "Callback Member";
    begin
        M."No." := 'A';
        M.Insert(true);
        exit('inserted, M strict ' + Format(M.IsStrict()));
    end;

    procedure AskOtherReadsBack(): Boolean
    var
        M: Record "Callback Member";
    begin
        M.SetStrict();
        exit(M.AskOther());
    end;
}
"#;

/// A record whose table code is running, passed by `var` to table code of a
/// second record of the same table and called there, reads and writes its
/// own globals. The call bound the second record's globals, the nearer frame
/// with the table's name: `SetStrict` set `Other`'s flag, so the insert
/// passed, and `IsStrict` read `Other`'s flag, so `AskOther` gave false.
#[test]
fn a_record_called_back_from_another_records_table_code_keeps_its_own_globals() {
    let call = |proc: &str| {
        run(
            &[
                ("/ws/CallbackMember.al", CALLBACK_MEMBER),
                ("/ws/CallbackProbe.al", CALLBACK_PROBE),
            ],
            "Callback Probe",
            proc,
            vec![],
        )
    };
    assert_eq!(
        error_message(call("CallBackThroughOther")),
        "strict via other"
    );
    assert_eq!(ok(call("AskOtherReadsBack")), Value::Boolean(true));
}

/// Lists and dictionaries that hold each other, directly or through a cycle.
const CYCLIC_COLLECTIONS: &str = r#"codeunit 50390 "Cyclic Collections"
{
    procedure ListsInACycle(): Boolean
    var
        A: List of [Integer];
        B: List of [Integer];
        C: List of [Integer];
        D: List of [Integer];
    begin
        A.Add(B);
        B.Add(A);
        C.Add(D);
        D.Add(C);
        exit(A = C);
    end;

    procedure ListsInACycleThatDiffer(): Boolean
    var
        A: List of [Integer];
        B: List of [Integer];
        C: List of [Integer];
        D: List of [Integer];
    begin
        A.Add(B);
        B.Add(A);
        B.Add(1);
        C.Add(D);
        D.Add(C);
        D.Add(2);
        exit(A <> C);
    end;

    procedure DictionariesHoldingThemselves(): Boolean
    var
        D1: Dictionary of [Integer, Integer];
        D2: Dictionary of [Integer, Integer];
    begin
        D1.Set(1, D1);
        D2.Set(1, D2);
        exit(D1 = D2);
    end;

    procedure SearchListInACycle(): Text
    var
        A: List of [Integer];
        B: List of [Integer];
        N: List of [Integer];
        E: List of [Integer];
    begin
        A.Add(B);
        B.Add(A);
        N.Add(E);
        exit(Format(B.Contains(N)) + '/' + Format(B.IndexOf(N)) + '/' + Format(B.LastIndexOf(N)) + '/' + Format(B.Remove(N)) + '/' + Format(B.Count()));
    end;

    procedure FindListInACycle(): Text
    var
        A: List of [Integer];
        B: List of [Integer];
        N: List of [Integer];
        E: List of [Integer];
    begin
        A.Add(B);
        B.Add(A);
        N.Add(E);
        E.Add(N);
        exit(Format(B.Contains(N)) + '/' + Format(B.IndexOf(N)) + '/' + Format(B.LastIndexOf(N)) + '/' + Format(B.Remove(N)) + '/' + Format(B.Count()));
    end;
}
"#;

/// Run `proc` of the codeunit `object` in `source` on a thread with the
/// interpreter's stack, as the test backend does, so a test measures the
/// runtime's own guards and not the 2 MiB stack of a test thread. A procedure
/// that has not returned after 60 seconds fails the test, and its thread is
/// left behind.
fn run_on_interpreter_stack(
    source: &'static str,
    object: &'static str,
    proc: &'static str,
    args: Vec<Value>,
) -> Eval {
    let (done, result) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .stack_size(crate::interpreter::dispatch::INTERP_STACK_BYTES)
        .spawn(move || {
            let _ = done.send(run(&[("/ws/Stack.al", source)], object, proc, args));
        })
        .expect("spawn the interpreter thread");
    result
        .recv_timeout(std::time::Duration::from_secs(60))
        .unwrap_or_else(|error| panic!("{proc} did not return: {error}"))
}

fn run_cyclic(proc: &'static str) -> Eval {
    run_on_interpreter_stack(CYCLIC_COLLECTIONS, "Cyclic Collections", proc, vec![])
}

/// Comparing two lists that hold each other walked the cycle in `Value::cmp`
/// until the stack overflowed and the process aborted. A pair of lists met
/// again in one comparison now counts as equal.
#[test]
fn comparing_lists_in_a_cycle_ends() {
    assert_eq!(ok(run_cyclic("ListsInACycle")), Value::Boolean(true));
    assert_eq!(
        ok(run_cyclic("ListsInACycleThatDiffer")),
        Value::Boolean(true)
    );
}

/// A dictionary that holds itself, compared with another that holds itself.
#[test]
fn comparing_dictionaries_that_hold_themselves_ends() {
    assert_eq!(
        ok(run_cyclic("DictionariesHoldingThemselves")),
        Value::Boolean(true)
    );
}

/// `Contains`, `IndexOf`, `LastIndexOf` and `Remove` compared the elements
/// while the receiver was locked, and through a cycle the comparison locked
/// the receiver again, so the thread waited on itself for good. They now
/// compare a copy of the elements when the value sought holds a list or
/// dictionary.
#[test]
fn searching_a_list_in_a_cycle_returns() {
    assert_eq!(
        ok(run_cyclic("SearchListInACycle")),
        Value::Text("No/0/0/No/1".into())
    );
    assert_eq!(
        ok(run_cyclic("FindListInACycle")),
        Value::Text("Yes/1/1/Yes/0".into())
    );
}

/// Values that double or grow to a length the test gives, past the text and
/// collection caps.
const GROWING_VALUES: &str = r#"codeunit 50393 "Growing Values"
{
    procedure DoubleText(): Integer
    var
        T: Text;
        I: Integer;
    begin
        T := 'x';
        for I := 1 to 40 do
            T := T + T;
        exit(StrLen(T));
    end;

    procedure DoubleTextBuilder(): Integer
    var
        TB: TextBuilder;
        I: Integer;
    begin
        TB.Append('x');
        for I := 1 to 40 do
            TB.Append(TB);
        exit(TB.Length());
    end;

    procedure DoubleTextBySubstitution(): Integer
    var
        T: Text;
        I: Integer;
    begin
        T := 'x';
        for I := 1 to 40 do
            T := StrSubstNo('%1%1', T);
        exit(StrLen(T));
    end;

    procedure GrowTextByReplace(): Integer
    var
        T: Text;
        I: Integer;
    begin
        T := 'x';
        for I := 1 to 40 do
            T := T.Replace('x', 'xxxxxxxxxxxxxxxx');
        exit(StrLen(T));
    end;

    procedure DoubleList(): Integer
    var
        L: List of [Integer];
        I: Integer;
    begin
        L.Add(1);
        for I := 1 to 40 do
            L.AddRange(L);
        exit(L.Count());
    end;

    procedure PadText(): Integer
    begin
        exit(StrLen(PadStr('', 2000000000)));
    end;

    procedure PadTextLeft(): Integer
    var
        T: Text;
    begin
        T := '';
        exit(StrLen(T.PadLeft(2000000000)));
    end;

    procedure FormatToWidth(): Integer
    begin
        exit(StrLen(Format(1, 2000000000)));
    end;

    procedure SplitIntoManyParts(): Integer
    var
        T: Text;
    begin
        T := PadStr('', 2000000, ',');
        exit(T.Split(',').Count());
    end;

    procedure HugeArray(): Integer
    var
        A: array[2000000000] of Integer;
    begin
        A[1] := 5;
        exit(A[1]);
    end;

    procedure ArrayAtTheLimit(): Integer
    var
        A: array[1000000] of Integer;
    begin
        A[1000000] := 5;
        exit(ArrayLen(A) + A[1000000]);
    end;

    procedure LargeTextsStillWork(): Integer
    var
        T: Text;
        TB: TextBuilder;
        L: List of [Integer];
        I: Integer;
    begin
        T := PadStr('', 1000000, 'x');
        TB.Append(T);
        TB.Append(T);
        for I := 1 to 1000 do
            L.Add(I);
        L.AddRange(L);
        exit(StrLen(T + T) + TB.Length() + L.Count());
    end;
}
"#;

fn run_growing(proc: &str) -> Eval {
    run(
        &[("/ws/Growing.al", GROWING_VALUES)],
        "Growing Values",
        proc,
        vec![],
    )
}

/// `T := T + T` in a loop asked for 1 TiB well inside the test's deadline.
/// Each way of growing a text now stops at `MAX_TEXT_BYTES` with an error.
#[test]
fn growing_a_text_past_the_limit_fails_the_test() {
    for proc in [
        "DoubleText",
        "DoubleTextBuilder",
        "DoubleTextBySubstitution",
        "GrowTextByReplace",
        "PadText",
        "PadTextLeft",
        "FormatToWidth",
    ] {
        let start = std::time::Instant::now();
        let message = error_message(run_growing(proc));
        assert!(message.contains("64 MiB"), "{proc}: {message}");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "{proc} took {:?}",
            start.elapsed()
        );
    }
}

/// `L.AddRange(L)` in a loop doubles a list, and `Split` makes a list of
/// one element for each separator. Both stop at `MAX_COLLECTION_LEN`.
#[test]
fn growing_a_list_past_the_limit_fails_the_test() {
    for proc in ["DoubleList", "SplitIntoManyParts"] {
        let message = error_message(run_growing(proc));
        assert!(message.contains("1000000 elements"), "{proc}: {message}");
    }
}

#[test]
fn texts_and_lists_under_the_limits_still_grow() {
    assert_eq!(
        ok(run_growing("LargeTextsStillWork")),
        Value::Integer(2_000_000 + 2_000_000 + 2_000)
    );
}

/// `array[2000000000] of Integer` made two billion values when declared.
/// Business Central does not compile an array of more than 1,000,000
/// elements, so the local runtime leaves such an array unbound.
#[test]
fn an_array_past_the_limit_is_not_made() {
    assert_eq!(
        error_message(run_growing("HugeArray")),
        "Not supported by the local runtime: unbound identifier: a"
    );
    assert_eq!(
        ok(run_growing("ArrayAtTheLimit")),
        Value::Integer(1_000_005)
    );
}

/// A Dictionary stops at `MAX_COLLECTION_LEN` entries. Filling one through AL
/// takes a million statements, so the test starts from a full one.
#[test]
fn a_dictionary_past_the_limit_fails_the_test() {
    use crate::interpreter::scope::{CallFrame, ScopeStack};
    use crate::interpreter::value::{Collection, DictEntries, MAX_COLLECTION_LEN};
    let entries: DictEntries = (0..MAX_COLLECTION_LEN)
        .map(|n| (n.to_string(), (Value::Integer(n as i64), Value::Integer(0))))
        .collect();
    let mut frame = CallFrame::new("Test", "Test");
    frame.bind("D", Value::Dict(Collection::new(entries, Some("Integer"))));
    let mut stack = ScopeStack::new();
    stack.push(frame);
    let mut ctx = DispatchCtx::new_pure(Arc::new(Workspace::new()));
    let mut call = |method: &str, key: i64| {
        crate::interpreter::records::dispatch_dict_method(
            "D",
            method,
            vec![Value::Integer(key), Value::Integer(1)],
            &mut stack,
            &mut ctx,
        )
    };
    let limit = MAX_COLLECTION_LEN as i64;
    assert!(error_message(call("Add", limit)).contains("1000000 elements"));
    assert!(error_message(call("Set", limit)).contains("1000000 elements"));
    // Set on a key that is there replaces its value.
    assert!(!call("Set", 7).is_error());
}

/// A `List of [Code[20]]` and a `Dictionary of [Integer, Text]` whose
/// arguments arrive as another type: Text for a Code element, a Char for an
/// Integer key. Business Central converts each argument to the declared
/// type, as it converts an argument to a typed parameter.
const TYPED_COLLECTION_ARGUMENTS: &str = r#"table 50990 "Typed Item"
{
    fields
    {
        field(1; "No."; Code[20]) { }
    }
    keys
    {
        key(PK; "No.") { }
    }
}

codeunit 50991 "Typed Collection Arguments"
{
    procedure CodeListFromText(): Text
    var
        L: List of [Code[20]];
    begin
        L.Add('abc');
        if not L.Contains('ABC') then
            exit('missing');
        exit(L.Get(1));
    end;

    procedure CodeListIndexOf(): Integer
    var
        L: List of [Code[20]];
        C: Code[20];
    begin
        C := 'xyz';
        L.Add(C);
        exit(L.IndexOf('XYZ'));
    end;

    procedure CodeListContainsCodeVariable(): Text
    var
        L: List of [Code[20]];
        C: Code[20];
        D: Code[20];
    begin
        C := 'xyz';
        D := 'XYZ';
        L.Add(C);
        if L.Contains(D) then
            exit('found');
        exit('missing');
    end;

    procedure CodeListFromField(): Text
    var
        R: Record "Typed Item";
        L: List of [Code[20]];
    begin
        R."No." := 'ITEM1';
        R.Insert();
        R.FindFirst();
        L.Add(R."No.");
        if L.Contains('ITEM1') then
            exit('found');
        exit('missing');
    end;

    procedure CodeListInsertSetAndRemove(): Text
    var
        L: List of [Code[20]];
        Old: Code[20];
    begin
        L.Add('a');
        L.Insert(1, 'b ');
        L.Set(2, 'c', Old);
        if not L.Remove('B') then
            exit('remove missed');
        exit(L.Get(1) + '/' + Old);
    end;

    procedure CodeListAddRangeOfTexts(): Integer
    var
        L: List of [Code[20]];
    begin
        L.AddRange('a', 'b');
        exit(L.LastIndexOf('B'));
    end;

    procedure ShortCodeListOverflows()
    var
        L: List of [Code[2]];
    begin
        L.Add('abc');
    end;

    procedure IntegerKeyFromChar(): Text
    var
        D: Dictionary of [Integer, Text];
        S: Text;
    begin
        S := 'abc';
        D.Add(S[1], 'x');
        if D.ContainsKey(97) then
            exit('found');
        exit('missing');
    end;
}
"#;

fn run_typed_collection(proc: &str) -> Eval {
    run(
        &[("/ws/TypedCollection.al", TYPED_COLLECTION_ARGUMENTS)],
        "Typed Collection Arguments",
        proc,
        vec![],
    )
}

/// `L.Add('abc')` on a `List of [Code[20]]` stores the Code `ABC`, so a
/// search with a Text literal, a Code variable of another case, or a Code
/// field's value finds it.
#[test]
fn a_list_of_code_converts_each_added_and_searched_value_to_code() {
    assert_eq!(
        ok(run_typed_collection("CodeListFromText")),
        Value::Code("ABC".into())
    );
    assert_eq!(
        ok(run_typed_collection("CodeListIndexOf")),
        Value::Integer(1)
    );
    assert_eq!(
        ok(run_typed_collection("CodeListContainsCodeVariable")),
        Value::Text("found".into())
    );
    assert_eq!(
        ok(run_typed_collection("CodeListFromField")),
        Value::Text("found".into())
    );
}

/// `Insert`, `Set`, `AddRange` and `Remove` convert their element the same
/// way, and the `var` old value of `Set` comes back as the stored Code:
/// `[A]`, then `[B, A]`, then `[B, C]` with `A` as the old value, then `[C]`.
#[test]
fn every_list_method_that_takes_an_element_converts_it() {
    assert_eq!(
        ok(run_typed_collection("CodeListInsertSetAndRemove")),
        Value::Text("C/A".into())
    );
    assert_eq!(
        ok(run_typed_collection("CodeListAddRangeOfTexts")),
        Value::Integer(2)
    );
}

/// A value longer than the element's `Code[N]` raises the overflow text
/// Business Central raises, as a Dictionary key does.
#[test]
fn a_list_element_longer_than_its_declared_length_raises() {
    assert!(
        error_message(run_typed_collection("ShortCodeListOverflows"))
            .contains("must be less than or equal to 2")
    );
}

/// `D.Add(S[1], 'x')` on a `Dictionary of [Integer, Text]` keys by the
/// character's code, so `ContainsKey(97)` finds the entry for `a`.
#[test]
fn an_integer_key_given_as_a_char_is_its_character_code() {
    assert_eq!(
        ok(run_typed_collection("IntegerKeyFromChar")),
        Value::Text("found".into())
    );
}

/// Lists that come out of `Dictionary.Keys()` and `Dictionary.Values()`.
/// Business Central types them by the dictionary's declaration, so the
/// list of lists takes `AddRange(T)` and the list of Code converts what it
/// adds.
const DICTIONARY_KEYS_AND_VALUES: &str = r#"codeunit 50992 "Dictionary Keys And Values"
{
    var
        Global: Dictionary of [Code[20], List of [Integer]];

    procedure ValuesThenAddRange(): Integer
    var
        D: Dictionary of [Integer, List of [Integer]];
        Vals: List of [List of [Integer]];
        Inner: List of [Integer];
    begin
        Inner.AddRange(1, 2, 3);
        D.Add(1, Inner);
        Vals := D.Values();
        Vals.AddRange(Inner);
        exit(Vals.Count());
    end;

    procedure KeysThenAdd(): Text
    var
        D: Dictionary of [Code[20], Integer];
        K: List of [Code[20]];
    begin
        D.Add('A', 1);
        K := D.Keys();
        K.Add('b');
        if K.Contains('B') then
            exit('found');
        exit('missing');
    end;

    procedure GlobalValuesThenAddRange(): Integer
    var
        Vals: List of [List of [Integer]];
        Inner: List of [Integer];
    begin
        Inner.AddRange(1, 2, 3);
        Global.Add('x', Inner);
        Vals := Global.Values();
        Vals.AddRange(Inner);
        exit(Vals.Count());
    end;
}
"#;

fn run_keys_and_values(proc: &str) -> Eval {
    run(
        &[("/ws/KeysAndValues.al", DICTIONARY_KEYS_AND_VALUES)],
        "Dictionary Keys And Values",
        proc,
        vec![],
    )
}

/// `Vals := D.Values()` for a `Dictionary of [Integer, List of [Integer]]`
/// gives a list of lists, so `Vals.AddRange(Inner)` adds `Inner` as one
/// element and the count is 2. A global dictionary types its values the
/// same way.
#[test]
fn a_values_list_of_lists_adds_a_list_as_one_element() {
    assert_eq!(
        ok(run_keys_and_values("ValuesThenAddRange")),
        Value::Integer(2)
    );
    assert_eq!(
        ok(run_keys_and_values("GlobalValuesThenAddRange")),
        Value::Integer(2)
    );
}

/// `K := D.Keys()` for a `Dictionary of [Code[20], Integer]` gives a list
/// of Code, so `K.Add('b')` stores `B` and `K.Contains('B')` finds it.
#[test]
fn a_keys_list_converts_what_it_adds_to_the_key_type() {
    assert_eq!(
        ok(run_keys_and_values("KeysThenAdd")),
        Value::Text("found".into())
    );
}

/// An array element passed to a `var` parameter, with an index the callee
/// moves or an index expression with a side effect. Business Central binds
/// the reference before the call, so the write back lands on the element
/// the caller named and the index runs once.
const VAR_ELEMENT_INDEX: &str = r#"codeunit 50993 "Var Element Index"
{
    var
        I: Integer;

    procedure IndexReadAfterCallee(): Text
    var
        Amounts: array[3] of Integer;
    begin
        I := 1;
        BumpAndMoveIndex(Amounts[I]);
        exit(Format(Amounts[1]) + '/' + Format(Amounts[2]));
    end;

    local procedure BumpAndMoveIndex(var N: Integer)
    begin
        I := 2;
        N += 1;
    end;

    procedure IndexEvaluatedTwice(): Text
    var
        Amounts: array[3] of Integer;
    begin
        I := 0;
        Bump(Amounts[NextIndex()]);
        exit(Format(Amounts[1]) + '/' + Format(Amounts[2]) + '/' + Format(I));
    end;

    local procedure NextIndex(): Integer
    begin
        I += 1;
        exit(I);
    end;

    local procedure Bump(var N: Integer)
    begin
        N += 1;
    end;

    procedure ListGetIntoSideEffectIndex(): Text
    var
        L: List of [Integer];
        Slots: array[3] of Integer;
    begin
        L.Add(9);
        I := 0;
        L.Get(1, Slots[NextIndex()]);
        exit(Format(Slots[1]) + '/' + Format(Slots[2]) + '/' + Format(I));
    end;

    procedure CharOfTextThroughVar(): Text
    var
        T: Text;
    begin
        T := 'abc';
        I := 1;
        UpperAndMoveIndex(T[I]);
        exit(T);
    end;

    local procedure UpperAndMoveIndex(var C: Char)
    begin
        I := 3;
        C := 'X';
    end;
}
"#;

fn run_var_element(proc: &str) -> Eval {
    run(
        &[("/ws/VarElementIndex.al", VAR_ELEMENT_INDEX)],
        "Var Element Index",
        proc,
        vec![],
    )
}

/// `Bump(Amounts[I])` where the callee sets `I := 2` before writing its
/// parameter still writes `Amounts[1]`, for an array element and for a
/// character of a Text.
#[test]
fn a_var_array_element_is_written_where_the_caller_indexed_it() {
    assert_eq!(
        ok(run_var_element("IndexReadAfterCallee")),
        Value::Text("1/0".into())
    );
    assert_eq!(
        ok(run_var_element("CharOfTextThroughVar")),
        Value::Text("Xbc".into())
    );
}

/// `Bump(Amounts[NextIndex()])` runs `NextIndex` once: the element it names
/// is bumped and the counter stays at 1.
#[test]
fn the_index_of_a_var_array_element_runs_once() {
    assert_eq!(
        ok(run_var_element("IndexEvaluatedTwice")),
        Value::Text("1/0/1".into())
    );
}

/// `L.Get(1, Slots[NextIndex()])` runs `NextIndex` once on the List path
/// too: the value lands in `Slots[1]` and the counter stays at 1.
#[test]
fn a_list_get_var_result_runs_its_element_index_once() {
    assert_eq!(
        ok(run_var_element("ListGetIntoSideEffectIndex")),
        Value::Text("9/0/1".into())
    );
}

/// Procedures overloaded on the table of a Record parameter or the object
/// of a Codeunit parameter. alc picks the declaration whose subtype is the
/// argument's, so each call runs the body written for its table.
const SUBTYPE_OVERLOADS: &str = r#"table 50994 "Overload Cust"
{
    fields
    {
        field(1; "No."; Code[20]) { }
    }
    keys
    {
        key(PK; "No.") { }
    }
}

table 50995 "Overload Vend"
{
    fields
    {
        field(1; "No."; Code[20]) { }
    }
    keys
    {
        key(PK; "No.") { }
    }
}

codeunit 50996 "Overload Helper A"
{
    procedure Name(): Text
    begin
        exit('a');
    end;
}

codeunit 50997 "Overload Helper B"
{
    procedure Name(): Text
    begin
        exit('b');
    end;
}

codeunit 50998 "Subtype Overloads"
{
    procedure Describe(C: Record "Overload Cust"): Text
    begin
        exit('cust');
    end;

    procedure Describe(V: Record "Overload Vend"): Text
    begin
        exit('vend');
    end;

    procedure ByRecordOverload(): Text
    var
        C: Record "Overload Cust";
        V: Record "Overload Vend";
    begin
        exit(Describe(C) + '|' + Describe(V));
    end;

    procedure ByTemporaryRecordOverload(): Text
    var
        V: Record "Overload Vend" temporary;
    begin
        exit(Describe(V));
    end;

    procedure Tag(var A: Codeunit "Overload Helper A"): Text
    begin
        exit('a:' + A.Name());
    end;

    procedure Tag(var B: Codeunit "Overload Helper B"): Text
    begin
        exit('b:' + B.Name());
    end;

    procedure ByCodeunitOverload(): Text
    var
        A: Codeunit "Overload Helper A";
        B: Codeunit "Overload Helper B";
    begin
        exit(Tag(B) + '|' + Tag(A));
    end;
}
"#;

fn run_subtype_overload(proc: &str) -> Eval {
    run(
        &[("/ws/SubtypeOverloads.al", SUBTYPE_OVERLOADS)],
        "Subtype Overloads",
        proc,
        vec![],
    )
}

/// `Describe(C) + '|' + Describe(V)` with one overload per table gives
/// `cust|vend`, and a temporary record of the second table still picks its
/// own overload.
#[test]
fn an_overload_is_chosen_by_the_table_of_its_record_argument() {
    assert_eq!(
        ok(run_subtype_overload("ByRecordOverload")),
        Value::Text("cust|vend".into())
    );
    assert_eq!(
        ok(run_subtype_overload("ByTemporaryRecordOverload")),
        Value::Text("vend".into())
    );
}

/// `Tag(B) + '|' + Tag(A)` with one overload per codeunit runs the body
/// declared for each argument's codeunit: each body names its own prefix,
/// so the first declaration run with B's value would show as `a:b`.
#[test]
fn an_overload_is_chosen_by_the_object_of_its_codeunit_argument() {
    assert_eq!(
        ok(run_subtype_overload("ByCodeunitOverload")),
        Value::Text("b:b|a:a".into())
    );
}

/// JSON values added to themselves or to a value they hold, the shapes of
/// the round 13 finding R13-RT-2.
const JSON_SELF_ADD: &str = r#"codeunit 50460 "Json Self Add"
{
    procedure ArrayAddedToItself(): Text
    var
        JA: JsonArray;
        Out: Text;
    begin
        JA.Add(1);
        JA.Add(JA);
        JA.WriteTo(Out);
        exit(Out);
    end;

    procedure ArrayAddedToItselfTwice(): Text
    var
        JA: JsonArray;
        Out: Text;
    begin
        JA.Add(1);
        JA.Add(JA);
        JA.Add(JA);
        JA.WriteTo(Out);
        exit(Format(JA.Count()) + ' ' + Out);
    end;

    procedure ObjectAddedToItself(): Text
    var
        JO: JsonObject;
        Out: Text;
    begin
        JO.Add('a', 1);
        JO.Add('self', JO);
        JO.Replace('a', JO);
        JO.WriteTo(Out);
        exit(Out);
    end;

    procedure ParentAddedToItsChild(): Text
    var
        JO: JsonObject;
        JA: JsonArray;
        Out: Text;
        Child: Text;
    begin
        JO.Add('a', JA);
        JA.Add(JO);
        JA.Insert(0, JO);
        JO.WriteTo(Out);
        JA.WriteTo(Child);
        exit(Out + ' ' + Child);
    end;

    procedure ArraySetToItself(): Text
    var
        JA: JsonArray;
        Out: Text;
    begin
        JA.Add(1);
        JA.Add(2);
        JA.Set(1, JA);
        JA.WriteTo(Out);
        exit(Out);
    end;

    procedure RootAddedToADeepChild(): Text
    var
        JO: JsonObject;
        Mid: JsonObject;
        Inner: JsonArray;
        Token: JsonToken;
        Deep: JsonArray;
        Out: Text;
    begin
        Mid.Add('inner', Inner);
        JO.Add('outer', Mid);
        JO.SelectToken('$.outer.inner', Token);
        Deep := Token.AsArray();
        Deep.Add(JO);
        JO.WriteTo(Out);
        exit(Out);
    end;
}
"#;

fn run_json_self_add(proc: &'static str) -> Eval {
    run_on_interpreter_stack(JSON_SELF_ADD, "Json Self Add", proc, vec![])
}

/// `JA.Add(JA)` put the array's own node among its items, so the next
/// `Add` or `WriteTo` walked the cycle until the stack overflowed and the
/// process aborted. A JSON value added to itself, or to a value it holds,
/// is now copied first, as a value that already has a parent is.
#[test]
fn a_json_value_added_to_itself_is_added_as_a_copy() {
    assert_eq!(
        ok(run_json_self_add("ArrayAddedToItself")),
        Value::Text("[1,[1]]".into())
    );
    assert_eq!(
        ok(run_json_self_add("ArrayAddedToItselfTwice")),
        Value::Text("3 [1,[1],[1,[1]]]".into())
    );
    assert_eq!(
        ok(run_json_self_add("ObjectAddedToItself")),
        Value::Text(r#"{"a":{"a":1,"self":{"a":1}},"self":{"a":1}}"#.into())
    );
    assert_eq!(
        ok(run_json_self_add("ArraySetToItself")),
        Value::Text("[1,[1,2]]".into())
    );
}

/// A root added to its child, and through a token to its grandchild, is
/// added as a copy of the root as it was before the call.
#[test]
fn a_json_value_added_to_a_value_it_holds_is_added_as_a_copy() {
    assert_eq!(
        ok(run_json_self_add("ParentAddedToItsChild")),
        Value::Text(r#"{"a":[{"a":[{"a":[]}]},{"a":[]}]} [{"a":[{"a":[]}]},{"a":[]}]"#.into())
    );
    assert_eq!(
        ok(run_json_self_add("RootAddedToADeepChild")),
        Value::Text(r#"{"outer":{"inner":[{"outer":{"inner":[]}}]}}"#.into())
    );
}

/// Lists nested one level per loop iteration, the shape of the round 13
/// finding R13-RT-1.
const DEEP_CHAINS: &str = r#"codeunit 50461 "Deep Chains"
{
    procedure CompareChains(Depth: Integer): Boolean
    var
        Cur: List of [Integer];
        Prev: List of [Integer];
        Other: List of [Integer];
        OtherPrev: List of [Integer];
        I: Integer;
    begin
        Cur.Add(1);
        Other.Add(1);
        for I := 1 to Depth do begin
            Prev := Cur;
            Clear(Cur);
            Cur.Add(Prev);
            OtherPrev := Other;
            Clear(Other);
            Other.Add(OtherPrev);
        end;
        exit(Cur = Other);
    end;
}
"#;

/// `Prev := Cur; Clear(Cur); Cur.Add(Prev)` in a loop nests a list one level
/// per iteration, and comparing two such chains 40,000 deep overflowed the
/// interpreter's stack and aborted the process.
#[test]
fn comparing_lists_nested_100000_deep_in_al_returns() {
    assert_eq!(
        ok(run_on_interpreter_stack(
            DEEP_CHAINS,
            "Deep Chains",
            "CompareChains",
            vec![Value::Integer(100_000)],
        )),
        Value::Boolean(true)
    );
}

/// Copies of one large text kept in a List, a Dictionary, an array and a
/// JsonArray, the shapes of the findings R13-RT-3 and SEC7-3. Each procedure
/// catches the error and returns how many copies it had kept.
const MANY_TEXTS: &str = r#"codeunit 50462 "Many Texts"
{
    procedure Doubled(): Text
    var
        T: Text;
        I: Integer;
    begin
        T := 'x';
        for I := 1 to 25 do
            T := T + T;
        exit(T);
    end;

    procedure InList(): Integer
    var
        L: List of [Text];
        T: Text;
        I: Integer;
    begin
        T := PadStr('', 16000000, 'x');
        asserterror for I := 1 to 64 do
            L.Add(T);
        exit(L.Count());
    end;

    procedure InDictionary(): Integer
    var
        D: Dictionary of [Integer, Text];
        T: Text;
        I: Integer;
    begin
        T := PadStr('', 16000000, 'x');
        asserterror for I := 1 to 64 do
            D.Add(I, T);
        exit(D.Count());
    end;

    procedure InArray(): Integer
    var
        Arr: array[32] of Text;
        T: Text;
        I: Integer;
    begin
        T := Doubled();
        asserterror for I := 1 to 32 do
            Arr[I] := T;
        exit(I - 1);
    end;

    procedure InJsonArray(): Integer
    var
        J: JsonArray;
        T: Text;
        I: Integer;
    begin
        T := Doubled();
        asserterror for I := 1 to 32 do
            J.Add(T);
        exit(J.Count());
    end;

    procedure InTextBuilders(): Integer
    var
        Builders: List of [TextBuilder];
        B: TextBuilder;
        T: Text;
        I: Integer;
    begin
        T := Doubled();
        asserterror for I := 1 to 32 do begin
            Clear(B);
            B.Append(T);
            Builders.Add(B);
        end;
        exit(Builders.Count());
    end;

    procedure Uncaught()
    var
        L: List of [Text];
        T: Text;
        I: Integer;
    begin
        T := Doubled();
        for I := 1 to 32 do
            L.Add(T);
    end;

    procedure AddAndRemove(): Integer
    var
        L: List of [Text];
        D: Dictionary of [Integer, Text];
        Arr: array[2] of Text;
        T: Text;
        I: Integer;
    begin
        T := Doubled();
        // Six copies of 32 MiB each time round, 1.5 GiB in all.
        for I := 1 to 8 do begin
            L.Add(T);
            L.RemoveAt(1);
            D.Set(1, T);
            Arr[1] := T;
            KeepInALocalList(T);
            L.Add(T);
            Clear(L);
        end;
        exit(L.Count());
    end;

    local procedure KeepInALocalList(T: Text)
    var
        Local: List of [Text];
    begin
        Local.Add(T);
        Local.Add(T);
    end;
}
"#;

/// A test that keeps many copies of a text each under the one-value cap took
/// memory at a gigabyte a second (R13-RT-3, SEC7-3). The copies a test's
/// Lists, Dictionaries, arrays, TextBuilders and JSON values hold now count
/// toward one total, and the addition that passes it is an AL error.
#[test]
fn copies_of_a_large_text_stop_at_the_test_budget() {
    use crate::interpreter::value::MAX_HELD_BYTES;
    // One procedure at a time, so the test holds one budget's worth.
    for (procedure, text_bytes) in [
        ("InList", 16_000_000),
        ("InDictionary", 16_000_000),
        ("InArray", 32 << 20),
        ("InJsonArray", 32 << 20),
        ("InTextBuilders", 32 << 20),
    ] {
        let kept = ok(run_on_interpreter_stack(
            MANY_TEXTS,
            "Many Texts",
            procedure,
            vec![],
        ));
        let Value::Integer(kept) = kept else {
            panic!("{procedure} returned {kept:?}");
        };
        let kept = usize::try_from(kept).expect("a count");
        assert!(kept >= 1, "{procedure} kept {kept}");
        assert!(
            kept * text_bytes <= MAX_HELD_BYTES,
            "{procedure} kept {kept} copies of {text_bytes} bytes"
        );
    }
    let message = error_message(run_on_interpreter_stack(
        MANY_TEXTS,
        "Many Texts",
        "Uncaught",
        vec![],
    ));
    assert!(message.contains("List.Add would make"), "{message}");
    assert!(
        message.contains("limit of 256 MiB for one test"),
        "{message}"
    );
}

/// Removing an element, replacing it, clearing a list and dropping a local
/// list give their bytes back, so a test that passes a large text through
/// its collections many times stays under the budget.
#[test]
fn removed_and_dropped_elements_leave_the_test_budget() {
    assert_eq!(
        ok(run_on_interpreter_stack(
            MANY_TEXTS,
            "Many Texts",
            "AddAndRemove",
            vec![],
        )),
        Value::Integer(0)
    );
}

/// `Outer.Contains(Other)` where Outer holds a list of 50,000 numbers 50,000
/// times and Other differs from it in the last number compares 2.5 billion
/// elements in one statement. The deadline and the cancel flag were read only
/// between loop iterations, so the test ran on for many minutes after the
/// runner gave up on it (R13-RT-4). The search now stops at the element
/// where the cancel flag is raised.
#[test]
fn a_cancel_request_stops_list_contains_on_a_list_of_lists() {
    use crate::interpreter::scope::{CallFrame, ScopeStack};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let (done, result) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .stack_size(crate::interpreter::dispatch::INTERP_STACK_BYTES)
        .spawn(move || {
            let inner: Vec<Value> = (1..=50_000).map(Value::Integer).collect();
            let mut other = inner.clone();
            other[49_999] = Value::Integer(0);
            let inner = Value::list(inner);
            let outer = Value::list(vec![inner; 50_000]);
            let mut frame = CallFrame::new("Test", "Test");
            frame.bind("Outer", outer);
            let mut stack = ScopeStack::new();
            stack.push(frame);
            let mut ctx = DispatchCtx::new_pure(Arc::new(Workspace::new()));
            ctx.set_cancel(flag);
            let _ = done.send(crate::interpreter::records::dispatch_list_method(
                "Outer",
                "Contains",
                vec![Value::list(other)],
                false,
                &mut stack,
                &mut ctx,
            ));
        })
        .expect("spawn the interpreter thread");
    std::thread::sleep(Duration::from_millis(300));
    let cancelled_at = Instant::now();
    cancel.store(true, Ordering::Relaxed);
    let message = error_message(
        result
            .recv_timeout(Duration::from_secs(30))
            .expect("Contains returns once the test is cancelled"),
    );
    assert_eq!(message, "interpreter cancelled in List.contains");
    assert!(
        cancelled_at.elapsed() < Duration::from_secs(10),
        "{:?}",
        cancelled_at.elapsed()
    );
}

/// The three shapes of the security finding SEC7-5, each of which ended the
/// test binary with a stack overflow before `child_for` copied a JSON value
/// added to itself.
const JSON_SELF_WRITE: &str = r#"codeunit 50463 "Json Self Write"
{
    procedure ArrayAddedToItself(): Integer
    var
        J: JsonArray;
        T: Text;
    begin
        J.Add(J);
        J.WriteTo(T);
        exit(StrLen(T));
    end;

    procedure ObjectAddedToItself(): Integer
    var
        O: JsonObject;
        T: Text;
    begin
        O.Add('self', O);
        O.WriteTo(T);
        exit(StrLen(T));
    end;

    procedure ArrayAddedAsItsOwnToken(): Integer
    var
        J: JsonArray;
        K: JsonToken;
        T: Text;
    begin
        K := J.AsToken();
        J.Add(K);
        J.WriteTo(T);
        exit(StrLen(T));
    end;
}
"#;

/// `J.Add(J)`, `O.Add('self', O)` and `J.Add(J.AsToken())` each add a copy,
/// and `WriteTo` returns the text of one level: `[[]]` and
/// `{"self":{}}`.
#[test]
fn a_json_value_written_after_it_was_added_to_itself_returns() {
    for (procedure, length) in [
        ("ArrayAddedToItself", 4),
        ("ObjectAddedToItself", 11),
        ("ArrayAddedAsItsOwnToken", 4),
    ] {
        assert_eq!(
            ok(run_on_interpreter_stack(
                JSON_SELF_WRITE,
                "Json Self Write",
                procedure,
                vec![],
            )),
            Value::Integer(length),
            "{procedure}"
        );
    }
}

const TEXTS_IN_VARIABLES: &str = r#"codeunit 50464 "Texts In Variables"
{
    var
        Reached: Integer;

    procedure InLocals(): Text
    var
        First: Integer;
    begin
        asserterror NineLocals();
        First := Reached;
        asserterror NineLocals();
        exit(Format(First) + ' ' + Format(Reached) + ' ' + GetLastErrorText());
    end;

    local procedure NineLocals()
    var
        T: Text;
        A: Text;
        B: Text;
        C: Text;
        D: Text;
        E: Text;
        F: Text;
        G: Text;
        H: Text;
    begin
        Reached := 0;
        T := PadStr('', 32000000, 'x');
        Reached := 1;
        A := T + 'a';
        Reached := 2;
        B := T + 'b';
        Reached := 3;
        C := T + 'c';
        Reached := 4;
        D := T + 'd';
        Reached := 5;
        E := T + 'e';
        Reached := 6;
        F := T + 'f';
        Reached := 7;
        G := T + 'g';
        Reached := 8;
        H := T + 'h';
        Reached := 9;
    end;

    procedure InFrames(): Text
    var
        First: Integer;
    begin
        asserterror Deep(PadStr('', 32000000, 'x'), 1);
        First := Reached;
        asserterror Deep(PadStr('', 32000000, 'x'), 1);
        exit(Format(First) + ' ' + Format(Reached) + ' ' + GetLastErrorText());
    end;

    local procedure Deep(T: Text; Depth: Integer)
    var
        L: Text;
    begin
        L := T + 'x';
        Reached := Depth;
        if Depth < 10 then
            Deep(L, Depth + 1);
    end;

    procedure ArrayInEachCall(): Integer
    var
        T: Text;
        I: Integer;
        Calls: Integer;
    begin
        T := PadStr('', 32000000, 'x');
        for I := 1 to 10 do begin
            KeepInALocalArray(T);
            Calls += 1;
        end;
        exit(Calls);
    end;

    local procedure KeepInALocalArray(T: Text)
    var
        Arr: array[1] of Text;
    begin
        Arr[1] := T;
    end;
}
"#;

/// A test held many texts under the one-value cap in plain variables and in
/// the frames of a recursion, where the held byte budget did not count them.
/// Each text a variable holds counts toward that budget until the
/// variable takes another value or its frame returns. Nine locals of 32 MB
/// stop at the ninth. A recursion whose frames hold a 32 MB parameter and a
/// 32 MB local stops at the call that would make the fifth frame. Both run
/// twice, and the second run stops at the same place because the first
/// run's frames gave their bytes back. An array local counts until its
/// procedure returns, so ten calls that each keep a 32 MB text in one run to
/// the end.
#[test]
fn texts_in_variables_and_frames_count_toward_the_test_budget() {
    let locals = ok(run_on_interpreter_stack(
        TEXTS_IN_VARIABLES,
        "Texts In Variables",
        "InLocals",
        vec![],
    ));
    let Value::Text(locals) = locals else {
        panic!("InLocals returned {locals:?}");
    };
    assert!(locals.starts_with("8 8 "), "{locals}");
    assert!(locals.contains("Assignment to 'H' would make"), "{locals}");
    assert!(locals.contains("limit of 256 MiB for one test"), "{locals}");

    let frames = ok(run_on_interpreter_stack(
        TEXTS_IN_VARIABLES,
        "Texts In Variables",
        "InFrames",
        vec![],
    ));
    let Value::Text(frames) = frames else {
        panic!("InFrames returned {frames:?}");
    };
    assert!(frames.starts_with("4 4 "), "{frames}");
    assert!(frames.contains("The call to 'Deep' would make"), "{frames}");
    assert!(frames.contains("limit of 256 MiB for one test"), "{frames}");

    assert_eq!(
        ok(run_on_interpreter_stack(
            TEXTS_IN_VARIABLES,
            "Texts In Variables",
            "ArrayInEachCall",
            vec![],
        )),
        Value::Integer(10)
    );
}

/// Tables shaped like the probe tables of checks-A5.md C7 and C8: lines A 3 and
/// A 4, head C with no lines.
const NEG_HEAD_TABLE: &str = r#"table 50196 "Neg Head"
{
    fields
    {
        field(1; Code; Code[20]) { }
        field(2; Balance; Decimal) { FieldClass = FlowField; CalcFormula = sum("Neg Line".Amount where("Head Code" = field(Code))); }
        field(3; NegBalance; Decimal) { FieldClass = FlowField; CalcFormula = - sum("Neg Line".Amount where("Head Code" = field(Code))); }
        field(4; NegAvg; Decimal) { FieldClass = FlowField; CalcFormula = - average("Neg Line".Amount where("Head Code" = field(Code))); }
        field(5; NegMin; Decimal) { FieldClass = FlowField; CalcFormula = - min("Neg Line".Amount where("Head Code" = field(Code))); }
        field(6; NegMax; Decimal) { FieldClass = FlowField; CalcFormula = - max("Neg Line".Amount where("Head Code" = field(Code))); }
        field(7; NegLookup; Decimal) { FieldClass = FlowField; CalcFormula = - lookup("Neg Line".Amount where("Head Code" = field(Code))); }
        field(8; NegExist; Boolean) { FieldClass = FlowField; CalcFormula = - exist("Neg Line" where("Head Code" = field(Code))); }
        field(9; NegCount; Integer) { FieldClass = FlowField; CalcFormula = - count("Neg Line" where("Head Code" = field(Code))); }
        field(10; Odd; Decimal) { FieldClass = FlowField; CalcFormula = sum("Neg Line".Amount where("Head Code" = field(upperlimit(Code)))); }
    }
    keys
    {
        key(PK; Code) { Clustered = true; }
    }
}
"#;

const NEG_LINE_TABLE: &str = r#"table 50197 "Neg Line"
{
    fields
    {
        field(1; "Entry No."; Integer) { }
        field(2; "Head Code"; Code[20]) { }
        field(3; Amount; Decimal) { }
    }
    keys
    {
        key(PK; "Entry No.") { Clustered = true; }
    }
}
"#;

const NEG_TESTS: &str = r#"codeunit 50198 "Neg Tests"
{
    local procedure Seed(Code: Code[20]; var Head: Record "Neg Head")
    var
        Line: Record "Neg Line";
    begin
        Head.Code := 'A';
        Head.Insert();
        Head.Code := 'C';
        Head.Insert();
        Line."Entry No." := 1;
        Line."Head Code" := 'A';
        Line.Amount := 3;
        Line.Insert();
        Line."Entry No." := 2;
        Line."Head Code" := 'A';
        Line.Amount := 4;
        Line.Insert();
        Head.Get(Code);
    end;

    procedure Sums(): Text
    var
        Head: Record "Neg Head";
    begin
        Seed('A', Head);
        Head.CalcFields(Balance, NegBalance);
        exit(Format(Head.Balance) + ' ' + Format(Head.NegBalance));
    end;

    procedure Kinds(Code: Code[20]): Text
    var
        Head: Record "Neg Head";
    begin
        Seed(Code, Head);
        Head.CalcFields(NegAvg, NegMin, NegMax, NegLookup, NegExist);
        exit(Format(Head.NegAvg) + ' ' + Format(Head.NegMin) + ' ' + Format(Head.NegMax) + ' ' + Format(Head.NegLookup) + ' ' + Format(Head.NegExist));
    end;

    procedure NegCount()
    var
        Head: Record "Neg Head";
    begin
        Seed('A', Head);
        Head.CalcFields(NegCount);
    end;

    procedure OddInsertWorks(): Integer
    var
        Head: Record "Neg Head";
    begin
        Seed('A', Head);
        exit(Head.Count());
    end;

    procedure OddCalcFields()
    var
        Head: Record "Neg Head";
    begin
        Seed('A', Head);
        Head.CalcFields(Odd);
    end;
}
"#;

fn run_neg(proc: &str, args: Vec<Value>) -> Eval {
    run(
        &[
            ("/ws/NegHead.al", NEG_HEAD_TABLE),
            ("/ws/NegLine.al", NEG_LINE_TABLE),
            ("/ws/NegTests.al", NEG_TESTS),
        ],
        "Neg Tests",
        proc,
        args,
    )
}

/// checks-A5.md C7 row 1: Balance=7 NegBalance=-7.
#[test]
fn a_negated_sum_flowfield_loads_and_negates() {
    assert_eq!(ok(run_neg("Sums", vec![])), Value::Text("7 -7".into()));
}

/// checks-A5.md C8: -average -3.5, -min -3, -max -4, -lookup 3, -exist No.
#[test]
fn a_leading_minus_on_each_formula_kind_matches_bc() {
    assert_eq!(
        ok(run_neg("Kinds", vec![Value::Code("A".into())])),
        Value::Text("-3.5 -3 -4 3 No".into())
    );
}

/// checks-A5.md C8, head C with no lines: -exist gives Yes.
#[test]
fn a_negated_exist_with_no_rows_is_true() {
    let text = match ok(run_neg("Kinds", vec![Value::Code("C".into())])) {
        Value::Text(text) => text,
        other => panic!("{other:?}"),
    };
    assert!(text.ends_with(" Yes"), "{text}");
}

/// checks-A5.md C8 row 1: BC fails `-count` with an error AL cannot catch.
#[test]
fn a_negated_count_flowfield_is_unsupported() {
    let message = error_message(run_neg("NegCount", vec![]));
    assert!(
        message.starts_with(crate::interpreter::value::UNSUPPORTED_PREFIX),
        "{message}"
    );
}

/// A formula the local parser refuses leaves the rest of the table usable.
#[test]
fn an_unparsed_calcformula_does_not_stop_the_table_loading() {
    assert_eq!(ok(run_neg("OddInsertWorks", vec![])), Value::Integer(2));
    let message = error_message(run_neg("OddCalcFields", vec![]));
    assert!(
        message.starts_with(crate::interpreter::value::UNSUPPORTED_PREFIX),
        "{message}"
    );
    assert!(message.contains("Odd"), "{message}");
}

/// The probe table of checks-A5.md round 3, C1, C3, C3b and C4.
const FIND_ROW_TABLE: &str = r#"table 50191 "Find Row"
{
    fields
    {
        field(1; Id; Integer) { }
        field(2; Amount; Decimal) { }
        field(3; Dt; Date) { }
        field(4; Txt; Text[30]) { }
    }
    keys
    {
        key(PK; Id) { Clustered = true; }
        key(ByAmount; Amount) { }
        key(ByDt; Dt) { }
        key(ByTxt; Txt) { }
    }
}
"#;

const FIND_ROW_TESTS: &str = r#"codeunit 50192 "Find Row Tests"
{
    local procedure SeedC1()
    var
        R: Record "Find Row";
    begin
        R.Id := 1;
        R.Amount := 0;
        R.Dt := 0D;
        R.Txt := '';
        R.Insert();
        R.Init();
        R.Id := 2;
        R.Insert();
        R.Init();
        R.Id := 3;
        R.Amount := -5;
        R.Dt := 20260101D;
        R.Txt := 'x';
        R.Insert();
    end;

    local procedure Ids(var R: Record "Find Row"): Text
    var
        Out: Text;
    begin
        if R.FindSet() then
            repeat
                Out += Format(R.Id);
            until R.Next() = 0;
        exit(Out);
    end;

    procedure SortC1(): Text
    var
        R: Record "Find Row";
        Out: Text;
    begin
        SeedC1();
        R.SetCurrentKey(Amount);
        Out := Ids(R);
        R.Ascending(false);
        Out += ' ' + Ids(R);
        R.Ascending(true);
        R.SetCurrentKey(Dt);
        Out += ' ' + Ids(R);
        R.SetCurrentKey(Txt);
        Out += ' ' + Ids(R);
        exit(Out);
    end;

    local procedure Seed3(var R: Record "Find Row")
    begin
        R.Id := 1;
        R.Amount := 30;
        R.Insert();
        R.Id := 2;
        R.Amount := 10;
        R.Insert();
        R.Id := 3;
        R.Amount := 20;
        R.Insert();
        R.Reset();
    end;

    procedure Step(CaseNo: Integer): Text
    var
        R: Record "Find Row";
        B: Record "Find Row";
        Moved: Integer;
    begin
        Seed3(R);
        case CaseNo of
            1: begin R.Get(2); Moved := R.Next(); end;
            2: begin R.Get(3); Moved := R.Next(); end;
            3: begin R.Get(2); Moved := R.Next(-1); end;
            4: begin R.Get(1); Moved := R.Next(-1); end;
            11: begin R.FindSet(); R.Get(3); Moved := R.Next(); end;
            12: begin R.FindSet(); R.Get(2); Moved := R.Next(); end;
            13: begin R.SetRange(Id, 1, 2); R.Get(1); Moved := R.Next(); end;
            14: begin R.SetRange(Id, 1, 2); R.Get(2); Moved := R.Next(); end;
            15: begin R.SetRange(Id, 1, 2); R.Get(3); Moved := R.Next(-1); end;
            16: begin R.SetRange(Id, 1, 2); R.Get(3); Moved := R.Next(); end;
            17: begin R.SetCurrentKey(Amount); R.Get(2); Moved := R.Next(); end;
            18: begin R.SetCurrentKey(Amount); R.Get(1); Moved := R.Next(); end;
            19: begin R.SetCurrentKey(Amount); R.Get(3); Moved := R.Next(-1); end;
            21: begin R.FindSet(); B.Get(2); B.Delete(); Moved := R.Next(); end;
            22: begin R.FindSet(); R.Next(); B.Get(3); B.Delete(); Moved := R.Next(); end;
            23: begin R.Find('-'); B.Get(2); B.Delete(); Moved := R.Next(); end;
            24: begin R.FindSet(); B.Get(1); B.Delete(); Moved := R.Next(); end;
            25: begin R.FindSet(); B.Get(2); B.Delete(); B.Get(3); B.Delete(); Moved := R.Next(); end;
        end;
        exit(Format(Moved) + ' ' + Format(R.Id));
    end;
}
"#;

fn run_find_row(proc: &str, args: Vec<Value>) -> Eval {
    run(
        &[
            ("/ws/FindRow.al", FIND_ROW_TABLE),
            ("/ws/FindRowTests.al", FIND_ROW_TESTS),
        ],
        "Find Row Tests",
        proc,
        args,
    )
}

/// checks-A5.md round 3, C1: an unassigned field sorts as its typed zero.
#[test]
fn an_unassigned_field_sorts_as_its_typed_zero() {
    assert_eq!(
        ok(run_find_row("SortC1", vec![])),
        Value::Text("312 213 123 123".into())
    );
}

/// checks-A5.md round 3: C3 (cases 1 to 4), C3b (11 to 19), C4 (21 to 25).
/// Each pair is the return value of Next and the Id afterwards.
#[test]
fn next_steps_from_the_buffer_as_bc_does() {
    let cases = [
        (1, "1 3"),
        (2, "0 3"),
        (3, "-1 1"),
        (4, "0 1"),
        (11, "0 3"),
        (12, "1 3"),
        (13, "1 2"),
        (14, "0 2"),
        (15, "-1 2"),
        (16, "0 3"),
        (17, "1 3"),
        (18, "0 1"),
        (19, "-1 2"),
        (21, "1 3"),
        (22, "0 2"),
        (23, "1 3"),
        (24, "1 2"),
        (25, "0 1"),
    ];
    let mut wrong = Vec::new();
    for (case_no, expected) in cases {
        let got = run_find_row("Step", vec![Value::Integer(case_no)]);
        let got = match got {
            Eval::Normal(Value::Text(t)) | Eval::Exit(Value::Text(t)) => t,
            Eval::Error(e) => format!("error: {}", e.message),
            other => format!("{other:?}"),
        };
        if got != expected {
            wrong.push(format!("case {case_no}: expected {expected}, got {got}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

const LIVE_NEXT_TESTS: &str = r#"codeunit 50195 "Live Next Tests"
{
    local procedure Add(Id: Integer; Amount: Decimal)
    var
        R: Record "Find Row";
    begin
        R.Id := Id;
        R.Amount := Amount;
        R.Insert();
    end;

    procedure OtherVariable(CaseNo: Integer): Text
    var
        R: Record "Find Row";
        R2: Record "Find Row";
        Out: Text;
        N: Integer;
    begin
        Add(1, 1);
        Add(2, 1);
        if CaseNo <> 3 then
            Add(3, 1);
        Add(4, 1);
        R.SetRange(Amount, 1);
        if R.FindSet() then
            repeat
                Out += Format(R.Id);
                if R.Id = 1 then
                    case CaseNo of
                        1, 2:
                            begin
                                if CaseNo = 1 then R2.Get(2) else R2.Get(4);
                                R2.Amount := 0;
                                R2.Modify();
                            end;
                        3:
                            begin
                                R2.Id := 3;
                                R2.Amount := 1;
                                R2.Insert();
                                R2.Id := 9;
                                R2.Insert();
                            end;
                    end;
                N += 1;
            until (R.Next() = 0) or (N >= 30);
        exit(Out);
    end;

    local procedure KeyLoop(var R: Record "Find Row"; Lock: Boolean): Text
    var
        Out: Text;
        N: Integer;
    begin
        R.Id := 1;
        R.Amount := 1;
        R.Insert();
        R.Id := 2;
        R.Amount := 2;
        R.Insert();
        R.Id := 3;
        R.Amount := 3;
        R.Insert();
        R.Reset();
        R.SetCurrentKey(Amount);
        R.FindSet(Lock);
        repeat
            Out += Format(R.Id) + '(' + Format(R.Amount) + ')';
            R.Amount += 10;
            R.Modify();
            N += 1;
        until (R.Next() = 0) or (N >= 30);
        Out := Format(N) + ' ' + Out + ' ';
        R.Reset();
        R.FindSet();
        repeat
            Out += Format(R.Id) + '(' + Format(R.Amount) + ')';
        until R.Next() = 0;
        exit(Out);
    end;

    procedure SortKeyModify(CaseNo: Integer): Text
    var
        R: Record "Find Row";
        T: Record "Find Row" temporary;
    begin
        case CaseNo of
            1: exit(KeyLoop(R, false));
            2: exit(KeyLoop(R, true));
            3: exit(KeyLoop(T, false));
            4: exit(KeyLoop(T, true));
        end;
    end;
}
"#;

fn run_live_next(proc: &str, case_no: i64) -> String {
    let got = run(
        &[
            ("/ws/FindRow.al", FIND_ROW_TABLE),
            ("/ws/LiveNextTests.al", LIVE_NEXT_TESTS),
        ],
        "Live Next Tests",
        proc,
        vec![Value::Integer(case_no)],
    );
    match got {
        Eval::Normal(Value::Text(t)) | Eval::Exit(Value::Text(t)) => t,
        Eval::Error(e) => format!("error: {}", e.message),
        other => format!("{other:?}"),
    }
}

/// checks-A5.md round 4, D4 (normal table): rows another variable changes
/// during a FindSet loop. A row moved out of the filter is skipped and a row
/// inserted after the current place is visited. The temporary rows of D4 need
/// `Record.Copy` with a shared table, which the local runtime lacks.
#[test]
fn next_sees_rows_another_variable_changes_as_bc_does() {
    let cases = [(1, "134"), (2, "123"), (3, "12349")];
    let mut wrong = Vec::new();
    for (case_no, expected) in cases {
        let got = run_live_next("OtherVariable", case_no);
        if got != expected {
            wrong.push(format!("D4-{case_no}: expected {expected}, got {got}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// checks-A5.md round 4, D5-1 to D5-4: a Modify of the sort key field during
/// a loop moves the row to its new place in the key, after which no row
/// follows. Normal and temporary, `FindSet()` and `FindSet(true)`.
#[test]
fn next_after_a_sort_key_modify_steps_from_the_new_place_as_bc_does() {
    let mut wrong = Vec::new();
    for case_no in 1..=4 {
        let got = run_live_next("SortKeyModify", case_no);
        let expected = "1 1(1) 1(11)2(2)3(3)";
        if got != expected {
            wrong.push(format!("D5-{case_no}: expected {expected}, got {got}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

const FLOW_LOOP_TESTS: &str = r#"codeunit 50196 "Flow Loop Tests"
{
    procedure Loop(): Integer
    var
        H: Record "Flow Head";
        Line: Record "Flow Line";
        I: Integer;
        N: Integer;
    begin
        for I := 1 to 50 do begin
            H.Code := Format(1000 + I);
            H.Insert();
            Line."Entry No." := I;
            Line."Head Code" := H.Code;
            Line.Amount := 1;
            Line.Insert();
        end;
        H.Reset();
        H.SetFilter(Balance, '>0');
        if H.FindSet() then
            repeat
                N += 1;
            until H.Next() = 0;
        exit(N);
    end;
}
"#;

/// A `Next` that walks the FindSet snapshot evaluates no FlowField filter: a
/// loop over 50 heads filtered on a FlowField evaluates the formula once per
/// head, for the FindSet.
#[test]
fn a_flowfield_filter_loop_evaluates_each_formula_once() {
    let before = crate::interpreter::records::flowfield_evaluations();
    let visited = ok(run(
        &[
            ("/ws/FlowHead.al", FLOW_HEAD_TABLE),
            ("/ws/FlowLine.al", FLOW_LINE_TABLE),
            ("/ws/FlowLoopTests.al", FLOW_LOOP_TESTS),
        ],
        "Flow Loop Tests",
        "Loop",
        vec![],
    ));
    let evaluations = crate::interpreter::records::flowfield_evaluations() - before;
    assert_eq!(visited, Value::Integer(50));
    assert_eq!(evaluations, 50);
}

const NEG_ZERO_TESTS: &str = r#"codeunit 50198 "Neg Zero Tests"
{
    procedure Run(): Text
    var
        H: Record "Neg Head";
        Dec: Decimal;
    begin
        H.Code := 'E';
        H.Insert();
        H.CalcFields(NegBalance, Balance, NegAvg, NegMin, NegMax);
        Dec := 0;
        Dec := -Dec;
        exit(Format(H.NegBalance) + ' ' + Format(H.NegBalance = 0) + ' ' + Format(H.Balance) + ' '
            + Format(H.NegAvg) + ' ' + Format(H.NegMin) + ' ' + Format(H.NegMax) + ' ' + Format(Dec));
    end;
}
"#;

/// checks-A5.md round 4, D6-1 to D6-5: a negated FlowField over no lines and a
/// negated zero Decimal format as `0`.
#[test]
fn a_negated_zero_formats_as_zero_as_bc_does() {
    let got = ok(run(
        &[
            ("/ws/NegHead.al", NEG_HEAD_TABLE),
            ("/ws/NegLine.al", NEG_LINE_TABLE),
            ("/ws/NegZeroTests.al", NEG_ZERO_TESTS),
        ],
        "Neg Zero Tests",
        "Run",
        vec![],
    ));
    assert_eq!(got, Value::Text("0 Yes 0 0 0 0 0".into()));
}

/// The probe tables of checks-A5.md round 3, C2: lines A 60, A 40, B 5 and
/// heads A, B, C.
const FLOW_HEAD_TABLE: &str = r#"table 50192 "Flow Head"
{
    fields
    {
        field(1; Code; Code[20]) { }
        field(2; Balance; Decimal) { FieldClass = FlowField; CalcFormula = sum("Flow Line".Amount where("Head Code" = field(Code))); }
        field(3; Note; Text[30]) { }
    }
    keys
    {
        key(PK; Code) { Clustered = true; }
    }
}
"#;

const FLOW_LINE_TABLE: &str = r#"table 50193 "Flow Line"
{
    fields
    {
        field(1; "Entry No."; Integer) { }
        field(2; "Head Code"; Code[20]) { }
        field(3; Amount; Decimal) { }
    }
    keys
    {
        key(PK; "Entry No.") { Clustered = true; }
    }
}
"#;

const FLOW_FILTER_TESTS: &str = r#"codeunit 50194 "Flow Filter Tests"
{
    local procedure AddLine(EntryNo: Integer; HeadCode: Code[20]; Amount: Decimal)
    var
        Line: Record "Flow Line";
    begin
        Line."Entry No." := EntryNo;
        Line."Head Code" := HeadCode;
        Line.Amount := Amount;
        Line.Insert();
    end;

    local procedure Seed(var H: Record "Flow Head")
    begin
        AddLine(1, 'A', 60);
        AddLine(2, 'A', 40);
        AddLine(3, 'B', 5);
        H.Code := 'A';
        H.Insert();
        H.Code := 'B';
        H.Insert();
        H.Code := 'C';
        H.Insert();
    end;

    local procedure One(var H: Record "Flow Head"): Text
    var
        T: Text;
    begin
        T := Format(H.Count()) + ' ' + Format(H.IsEmpty()) + ' ';
        if H.FindFirst() then
            T += H.Code + ',' + Format(H.Balance)
        else
            T += 'false';
        T += ' ';
        if H.FindSet() then
            repeat
                T += H.Code;
            until H.Next() = 0;
        exit(T + '|');
    end;

    local procedure Rows(var H: Record "Flow Head"): Text
    var
        Out: Text;
    begin
        H.SetFilter(Balance, '>0');
        Out := One(H);
        H.SetRange(Balance, 100);
        Out += One(H);
        H.SetRange(Balance, 0);
        Out += One(H);
        H.Reset();
        exit(Out);
    end;

    local procedure Probe(var H: Record "Flow Head"): Text
    var
        Out: Text;
    begin
        Seed(H);
        Out := Rows(H);
        H.Get('A');
        H.CalcFields(Balance);
        H.Modify();
        AddLine(4, 'A', -100);
        Out += Rows(H);
        H.Get('A');
        exit(Out + Format(H.Balance));
    end;

    procedure Normal(): Text
    var
        H: Record "Flow Head";
    begin
        exit(Probe(H));
    end;

    procedure Temporary(): Text
    var
        H: Record "Flow Head" temporary;
    begin
        exit(Probe(H));
    end;

    procedure Writes(): Text
    var
        H: Record "Flow Head";
        Check: Record "Flow Head";
    begin
        Seed(H);
        H.SetFilter(Balance, '>0');
        H.ModifyAll(Note, 'x');
        Check.SetRange(Note, 'x');
        H.SetRange(Balance, 0);
        H.DeleteAll();
        H.Reset();
        exit(Format(Check.Count()) + ' ' + Format(H.Count()) + ' ' + Format(H.Get('C')));
    end;
}
"#;

fn run_flow_filter(proc: &str) -> Value {
    ok(run(
        &[
            ("/ws/FlowHead.al", FLOW_HEAD_TABLE),
            ("/ws/FlowLine.al", FLOW_LINE_TABLE),
            ("/ws/FlowFilterTests.al", FLOW_FILTER_TESTS),
        ],
        "Flow Filter Tests",
        proc,
        vec![],
    ))
}

/// checks-A5.md round 3, C2: a filter on a FlowField tests the value
/// calculated per row and ignores the stored cell.
#[test]
fn a_flowfield_filter_tests_the_value_calculated_per_row() {
    let before = "2 No A,0 AB|1 No A,0 A|1 No C,0 C|";
    assert_eq!(
        run_flow_filter("Normal"),
        Value::Text(format!("{before}1 No B,0 B|0 Yes false |2 No A,0 AC|0"))
    );
    // The temporary record keeps the 100 that CalcFields; Modify stored, and
    // the filter still tests the calculated 0 (C2 rows 7 and 9).
    assert_eq!(
        run_flow_filter("Temporary"),
        Value::Text(format!("{before}1 No B,0 B|0 Yes false |2 No A,100 AC|100"))
    );
}

/// ModifyAll and DeleteAll select their rows by the calculated FlowField too.
#[test]
fn modifyall_and_deleteall_select_rows_by_the_calculated_flowfield() {
    assert_eq!(run_flow_filter("Writes"), Value::Text("2 2 No".into()));
}

/// A filter on a FlowField the local runtime cannot calculate raises the
/// unsupported error.
#[test]
fn a_filter_on_an_uncalculable_flowfield_is_unsupported() {
    let cu = r#"codeunit 50199 "Neg Filter Tests"
{
    procedure FilterNegCount(): Integer
    var
        Head: Record "Neg Head";
    begin
        Head.Code := 'A';
        Head.Insert();
        Head.SetRange(NegCount, 0);
        exit(Head.Count());
    end;

    procedure FilterOdd(): Integer
    var
        Head: Record "Neg Head";
    begin
        Head.Code := 'A';
        Head.Insert();
        Head.SetRange(Odd, 0);
        exit(Head.Count());
    end;
}
"#;
    for proc in ["FilterNegCount", "FilterOdd"] {
        let message = error_message(run(
            &[
                ("/ws/NegHead.al", NEG_HEAD_TABLE),
                ("/ws/NegLine.al", NEG_LINE_TABLE),
                ("/ws/NegFilterTests.al", cu),
            ],
            "Neg Filter Tests",
            proc,
            vec![],
        ));
        assert!(
            message.starts_with(crate::interpreter::value::UNSUPPORTED_PREFIX),
            "{proc}: {message}"
        );
    }
}

/// checks-A5.md round 3, C5: a temporary record stores the value CalcFields
/// calculated when it is modified, and Get reads it back until the next
/// CalcFields. A normal record does not store it.
#[test]
fn calcfields_then_modify_on_a_temporary_record_keeps_the_value() {
    let cu = r#"codeunit 50200 "Calc Modify Tests"
{
    local procedure AddLine(EntryNo: Integer; Amount: Decimal)
    var
        Line: Record "Neg Line";
    begin
        Line."Entry No." := EntryNo;
        Line."Head Code" := 'A';
        Line.Amount := Amount;
        Line.Insert();
    end;

    local procedure Probe(var Head: Record "Neg Head"): Text
    var
        Out: Text;
    begin
        AddLine(1, 3);
        AddLine(2, 4);
        Head.Code := 'A';
        Head.Insert();
        Head.CalcFields(Balance);
        Out := Format(Head.Balance);
        Head.Modify();
        Clear(Head.Balance);
        Head.Get('A');
        Out += ' ' + Format(Head.Balance);
        AddLine(3, 10);
        Head.Get('A');
        Out += ' ' + Format(Head.Balance);
        Head.CalcFields(Balance);
        exit(Out + ' ' + Format(Head.Balance));
    end;

    procedure Temporary(): Text
    var
        Head: Record "Neg Head" temporary;
    begin
        exit(Probe(Head));
    end;

    procedure Normal(): Text
    var
        Head: Record "Neg Head";
    begin
        exit(Probe(Head));
    end;
}
"#;
    let files = [
        ("/ws/NegHead.al", NEG_HEAD_TABLE),
        ("/ws/NegLine.al", NEG_LINE_TABLE),
        ("/ws/CalcModifyTests.al", cu),
    ];
    assert_eq!(
        ok(run(&files, "Calc Modify Tests", "Temporary", vec![])),
        Value::Text("7 7 7 17".into())
    );
    assert_eq!(
        ok(run(&files, "Calc Modify Tests", "Normal", vec![])),
        Value::Text("7 0 0 17".into())
    );
}

const CALC_ROW_TABLE: &str = r#"table 50320 "Calc Row"
{
    fields
    {
        field(1; Id; Integer) { }
        field(4; Txt; Text[30]) { }
    }
    keys
    {
        key(PK; Id) { Clustered = true; }
    }
}
"#;

const CALC_ROW_TESTS: &str = r#"codeunit 50321 "Calc Row Tests"
{
    procedure Plain(): Text
    var
        T: Record "Calc Row" temporary;
    begin
        T.Txt := 'kept';
        T.CalcFields(Txt);
        exit(T.Txt);
    end;

    procedure Qualified(): Text
    var
        T: Record "Calc Row" temporary;
    begin
        T.Txt := 'kept';
        T.CalcFields(T.Txt);
        exit(T.Txt);
    end;

    procedure QualifiedFilter(): Integer
    var
        T: Record "Calc Row" temporary;
    begin
        T.Id := 1;
        T.Txt := 'a';
        T.Insert();
        T.Id := 2;
        T.Txt := 'b';
        T.Insert();
        T.SetRange(T.Txt, 'b');
        exit(T.Count());
    end;

    procedure Caught(): Text
    var
        T: Record "Calc Row" temporary;
    begin
        asserterror T.CalcFields(Txt);
        exit(GetLastErrorText());
    end;
}
"#;

/// checks-A5.md round 4, D3-1: CalcFields on a normal field raises an AL
/// error, and asserterror catches it.
#[test]
fn calcfields_on_a_normal_field_raises_the_bc_error() {
    let files = [
        ("/ws/CalcRow.al", CALC_ROW_TABLE),
        ("/ws/CalcRowTests.al", CALC_ROW_TESTS),
    ];
    let expected = "The Txt field in the Calc Row table must be a FlowField.";
    for proc in ["Plain", "Qualified"] {
        assert_eq!(
            error_message(run(&files, "Calc Row Tests", proc, vec![])),
            expected,
            "{proc}"
        );
    }
    assert_eq!(
        ok(run(&files, "Calc Row Tests", "Caught", vec![])),
        Value::Text(expected.into())
    );
    assert_eq!(
        ok(run(&files, "Calc Row Tests", "QualifiedFilter", vec![])),
        Value::Integer(1),
        "a field argument written as Rec.Field"
    );
}

#[test]
fn unsupported_session_and_conversion_calls_escape_asserterror() {
    let cu = r#"codeunit 50101 "Unsupported Cases"
{
    procedure Language()
    begin
        asserterror GlobalLanguage(1030);
    end;
    procedure Formula()
    var F: DateFormula;
    begin
        asserterror Evaluate(F, '<1WD>');
    end;
    procedure JsonDate()
    var J: JsonValue; D: Date;
    begin
        J.SetValue('invalid');
        asserterror D := J.AsDate();
    end;
    procedure SharedCopy()
    var A: Record Item temporary; B: Record Num temporary;
    begin
        asserterror A.Copy(B, true);
    end;
    procedure OtherTable()
    var A: Record Item; B: Record Num;
    begin
        asserterror A.TransferFields(B);
    end;
    procedure ThirdArgument()
    var A: Record Item; B: Record Item;
    begin
        asserterror A.TransferFields(B, false, true);
    end;
    procedure InvalidFlag()
    var A: Record Item; B: Record Item;
    begin
        asserterror A.TransferFields(B, 1);
    end;
}"#;
    for (proc, detail) in [
        ("Language", "1033"),
        ("Formula", "WD"),
        ("JsonDate", "AsDate"),
        ("SharedCopy", "Copy"),
        ("OtherTable", "TransferFields"),
        ("ThirdArgument", "TransferFields"),
        ("InvalidFlag", "TransferFields"),
    ] {
        let result = run(
            &[
                ("/ws/Item.al", ITEM_TABLE),
                ("/ws/Num.al", NUM_TABLE),
                ("/ws/Cases.al", cu),
            ],
            "Unsupported Cases",
            proc,
            vec![],
        );
        let Eval::Error(error) = result else {
            panic!("{proc}: {result:?}")
        };
        assert_eq!(
            error.error_type.as_deref(),
            Some(crate::interpreter::value::ERROR_TYPE_UNSUPPORTED),
            "{proc}: {error:?}"
        );
        assert!(error.message.contains(detail), "{proc}: {error:?}");
    }
}

const COPY_CASES: &str = r#"codeunit 50101 "Copy Cases"
{
    procedure Shared(): Text
    var
        A: Record Item temporary;
        B: Record Item temporary;
        Result: Text;
    begin
        B.Copy(A, true);
        B."No." := 'A';
        B.Insert();
        A.Get('A');
        A.Description := 'changed';
        A.Modify();
        B.Get('A');
        Result := B.Description;
        A."No." := 'B';
        A.Insert();
        A.SetRange("No.", 'A', 'B');
        A.FindSet();
        B.Copy(A, true);
        B.Next();
        Result := Result + A."No." + B."No.";
        B.SetRange("No.", 'B');
        Result := Result + Format(A.Count()) + Format(B.Count());
        B.Delete();
        exit(Result + Format(A.Count()));
    end;

    procedure Rebind(): Text
    var
        A: Record Item temporary;
        B: Record Item temporary;
        C: Record Item temporary;
        D: Record Item temporary;
    begin
        A."No." := 'A';
        A.Insert();
        B.Copy(A, true);
        D.Copy(B, true);
        A.Copy(C, true);
        C."No." := 'C';
        C.Insert();
        Clear(B);
        D.Get('A');
        A.Get('C');
        exit(D."No." + A."No." + Format(B.Count()));
    end;

    procedure PrivateCopy(): Text
    var
        A: Record Item temporary;
        B: Record Item temporary;
        C: Record Item temporary;
    begin
        A."No." := 'A';
        A.Insert();
        A.SetRange("No.", 'A');
        A.FindFirst();
        B."No." := 'B';
        B.Insert();
        B.Copy(A);
        C.Copy(A, false);
        if B.Count() + C.Count() <> 0 then
            Error('Rows shared');
        B.Reset();
        exit(B."No." + C.GetFilter("No.") + Format(B.Count()) + Format(C.Count()));
    end;

    procedure Persistent()
    var
        A: Record Item;
        B: Record Item;
        T: Record Item temporary;
    begin
        asserterror A.Copy(B, true);
        asserterror T.Copy(A, true);
        asserterror A.Copy(T, true);
    end;
}
"#;

#[test]
fn record_copy_shares_only_rows_and_keeps_invocations_isolated() {
    let files = [("/ws/Item.al", ITEM_TABLE), ("/ws/Copy.al", COPY_CASES)];
    for (proc, expected) in [
        ("Shared", "changedAB211"),
        ("Rebind", "AC0"),
        ("PrivateCopy", "AA10"),
        ("Shared", "changedAB211"),
    ] {
        assert_eq!(
            ok(run(&files, "Copy Cases", proc, vec![])),
            Value::Text(expected.into()),
            "{proc}"
        );
    }
    ok(run(&files, "Copy Cases", "Persistent", vec![]));
}

#[test]
fn transfer_fields_respects_composite_keys_and_skips_validation() {
    let table = r#"table 50110 "Transfer Line"
{
    fields
    {
        field(1; Amount; Integer)
        {
            trigger OnValidate()
            begin
                Error('TransferFields ran OnValidate');
            end;
        }
        field(2; Document; Code[10]) { }
        field(3; Note; Text[20]) { }
        field(4; LineNo; Integer) { }
    }
    keys { key(PK; Document, LineNo) { } key(ByAmount; Amount) { } }
}"#;
    let cu = r#"codeunit 50111 "Transfer Cases"
{
    procedure CheckFields()
    var Src: Record "Transfer Line"; Dest: Record "Transfer Line";
    begin
        Src.Document := 'A';
        Src.LineNo := 10;
        Src.Amount := 42;
        Dest.Document := 'B';
        Dest.LineNo := 20;
        Dest.Note := 'stale';
        Dest.Insert();
        Dest.SetCurrentKey(Amount);
        Dest.SetRange(Document, 'B');
        Dest.TransferFields(Src, false);
        Dest.TestField(Document, 'B');
        Dest.TestField(LineNo, 20);
        Dest.TestField(Amount, 42);
        Dest.TestField(Note, '');
        if Dest.GetFilter(Document) <> 'B' then
            Error('Lost filter');
        Dest.Get('B', 20);
        Dest.TestField(Note, 'stale');
        Dest.TransferFields(Src, true);
        Dest.TestField(Document, 'A');
        Dest.TestField(LineNo, 10);
        Dest.TestField(Amount, 42);
        Src.LineNo := 30;
        Dest.TransferFields(Src);
        Dest.TestField(LineNo, 30);
    end;
}"#;
    ok(run(
        &[("/ws/Line.al", table), ("/ws/Cases.al", cu)],
        "Transfer Cases",
        "CheckFields",
        vec![],
    ));
}

#[test]
fn transfer_fields_reads_temporary_buffers_without_sharing_rows() {
    let cu = r#"codeunit 50111 "Transfer Cases"
{
    procedure CheckBuffers()
    var
        Src: Record Item temporary;
        AliasItem: Record Item temporary;
        Dest: Record Item temporary;
        Persisted: Record Item;
    begin
        Src."No." := 'A';
        Src.Insert();
        AliasItem.Copy(Src, true);
        AliasItem.Description := 'unsaved';
        Dest.TransferFields(AliasItem, false);
        Dest.TestField("No.", '');
        Dest.TestField(Description, 'unsaved');
        if not Dest.IsEmpty() then
            Error('Shared source rows');
        Persisted.TransferFields(AliasItem, true);
        Persisted.TestField("No.", 'A');
        Persisted.TestField(Description, 'unsaved');
        Persisted."No." := 'B';
        Dest.TransferFields(Persisted);
        Dest.Insert();
        if Src.Get('B') or not Persisted.IsEmpty() then
            Error('Leaked temporary insert');
        Src.Get('A');
        Src.TestField(Description, '');
    end;
}"#;
    ok(run(
        &[("/ws/Item.al", ITEM_TABLE), ("/ws/Cases.al", cu)],
        "Transfer Cases",
        "CheckBuffers",
        vec![],
    ));
}
