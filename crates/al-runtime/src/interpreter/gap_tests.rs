//! AL the local runtime does not follow raises a tagged error, which
//! `asserterror` does not catch, so a test that expects an error cannot pass
//! on a gap of the runtime. AL that Business Central itself refuses still
//! raises an error `asserterror` catches (checks-A5.md round 4, D7 to D9).

use std::sync::Arc;

use crate::interpreter::dispatch::{dispatch_call, DispatchCtx, INTERP_STACK_BYTES};
use crate::interpreter::scope::Eval;
use crate::interpreter::value::{Value, ERROR_TYPE_UNSUPPORTED};
use crate::test_support::MockSource as Workspace;

const GAP_ROW_TABLE: &str = r#"table 50310 "Gap Row"
{
    fields
    {
        field(1; Id; Integer) { }
        field(2; "Other No."; Code[20]) { TableRelation = "Not In Workspace"; }
    }
    keys
    {
        key(PK; Id) { Clustered = true; }
    }
}
"#;

const GAP_TESTS: &str = r#"codeunit 50311 "Gap Tests"
{
    procedure Forever()
    begin
        Forever();
    end;

    procedure Depth()
    begin
        asserterror Forever();
    end;

    procedure GuidFilterPlaceholder()
    var
        R: Record "Gap Row";
        G: Guid;
    begin
        asserterror R.SetFilter(Id, '%1', G);
    end;

    procedure DurationInJson()
    var
        JV: JsonValue;
        D: Duration;
    begin
        asserterror JV.SetValue(D);
    end;

    procedure MissingObject()
    var
        Missing: Codeunit "Not In Workspace";
    begin
        asserterror Missing.Run();
    end;

    procedure MissingProcedure()
    begin
        asserterror NoSuchProcedure();
    end;

    procedure UndeclaredEnum()
    var
        I: Integer;
    begin
        asserterror I := "Not In Workspace"::High.AsInteger();
    end;

    procedure WeekdayUnit(): Date
    var
        F: DateFormula;
    begin
        if not Evaluate(F, '<wd2>') then
            exit(0D);
        exit(CalcDate(F, DMY2Date(25, 11, 2026)));
    end;

    procedure InvalidWeekdayTerm(): Boolean
    var
        F: DateFormula;
    begin
        asserterror Evaluate(F, '<WD2+1X>');
        exit(Evaluate(F, '<WD2+1X>'));
    end;

    procedure UnsupportedWeekday()
    var
        F: DateFormula;
    begin
        asserterror Evaluate(F, '<CWD>');
    end;

    procedure NumberAfterUnit()
    var
        D: Date;
    begin
        asserterror D := CalcDate('<D10>', DMY2Date(25, 11, 2026));
    end;

    procedure CurrentWeekday()
    var
        D: Date;
    begin
        asserterror D := CalcDate('<CWD>', DMY2Date(25, 11, 2026));
    end;

    procedure JsonSlice()
    var
        JO: JsonObject;
        Tok: JsonToken;
    begin
        JO.ReadFrom('{"a":[1,2,3]}');
        asserterror JO.SelectToken('$.a[0:2]', Tok);
    end;

    procedure RelationToMissingTable()
    var
        R: Record "Gap Row";
    begin
        R.Id := 1;
        R."Other No." := 'X';
        asserterror R.Validate("Other No.");
    end;

    procedure NoNumberAfterCurrent(): Text
    var
        D: Date;
    begin
        asserterror D := CalcDate('<CX>', DMY2Date(25, 11, 2026));
        exit(GetLastErrorText());
    end;

    procedure NoTimeUnit(): Text
    var
        D: Date;
    begin
        asserterror D := CalcDate('<1X>', DMY2Date(25, 11, 2026));
        exit(GetLastErrorText());
    end;
}
"#;

fn run_gap(proc: &str) -> Eval {
    let proc = proc.to_string();
    std::thread::Builder::new()
        .stack_size(INTERP_STACK_BYTES)
        .spawn(move || {
            let ws = Arc::new(Workspace::new());
            for (path, src) in [
                ("/ws/GapRow.al", GAP_ROW_TABLE),
                ("/ws/GapTests.al", GAP_TESTS),
            ] {
                ws.file_index
                    .add_file(std::path::PathBuf::from(path), src.to_string());
            }
            let mut ctx = DispatchCtx::new_with_records(ws, Default::default());
            dispatch_call(Some("Gap Tests"), &proc, vec![], &mut ctx)
        })
        .expect("spawn gap test thread")
        .join()
        .expect("gap test thread panicked")
}

/// Each site raises the tagged error through `asserterror`. The depth limit
/// is a gap: Business Central completes 600 calls and stops near 993 (D7).
/// The CalcDate formulas work on the server (D8-1, D8-6).
#[test]
fn asserterror_does_not_catch_a_local_runtime_gap() {
    let sites = [
        "Depth",
        "MissingObject",
        "MissingProcedure",
        "UndeclaredEnum",
        "UnsupportedWeekday",
        "NumberAfterUnit",
        "CurrentWeekday",
        "JsonSlice",
        "RelationToMissingTable",
        "GuidFilterPlaceholder",
        "DurationInJson",
    ];
    let mut wrong = Vec::new();
    for site in sites {
        match run_gap(site) {
            Eval::Error(error) if error.error_type.as_deref() == Some(ERROR_TYPE_UNSUPPORTED) => {}
            other => wrong.push(format!("{site}: {other:?}")),
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// checks-A5.md round 4, D8-7 and D8-8: a date formula Business Central
/// refuses raises an error `asserterror` catches, with the server's text.
#[test]
fn asserterror_catches_a_date_formula_bc_refuses() {
    let text = |proc: &str| match run_gap(proc) {
        Eval::Normal(Value::Text(t)) | Eval::Exit(Value::Text(t)) => t,
        other => format!("{other:?}"),
    };
    assert_eq!(
        text("NoNumberAfterCurrent"),
        "The date formula 'CX' should include a number."
    );
    assert_eq!(
        text("NoTimeUnit"),
        "The date formula '1X' should include a time unit.\n\nTime units can be: D,WD,W,M,Q, \
         or Y.\nC, meaning current time unit based on date, can be specified as a prefix to the \
         time unit."
    );
}

#[test]
fn calcdate_weekday_evaluate_writes_back_and_invalid_terms_are_catchable() {
    use crate::interpreter::dispatch::test_support::ok;
    let expected = crate::interpreter::value::al_days_from_ymd(2026, 12, 1);
    assert_eq!(ok(run_gap("WeekdayUnit")), Value::Date(expected));
    assert_eq!(ok(run_gap("InvalidWeekdayTerm")), Value::Boolean(false));
}
