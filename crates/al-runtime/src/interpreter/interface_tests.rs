//! Interface variables: a codeunit assigned to one runs when a method is
//! called through it, also after it is passed as a parameter (server row
//! try.iface). A call through an interface that holds no codeunit is not
//! run locally.

use std::sync::Arc;

use crate::interpreter::dispatch::{dispatch_call, DispatchCtx};
use crate::interpreter::scope::Eval;
use crate::interpreter::value::{Value, ERROR_TYPE_UNSUPPORTED};
use crate::test_support::MockSource as Workspace;

const SOURCES: &[(&str, &str)] = &[
    (
        "/ws/Shape.al",
        r#"interface "Shape"
{
    procedure Surface(): Integer;
    procedure Grow(var Size: Integer);
}
"#,
    ),
    (
        "/ws/Square.al",
        r#"codeunit 50400 "Square" implements "Shape"
{
    procedure Surface(): Integer
    begin
        exit(4);
    end;

    procedure Grow(var Size: Integer)
    begin
        Size := Size * 2;
    end;
}
"#,
    ),
    (
        "/ws/Circle.al",
        r#"codeunit 50401 "Circle" implements "Shape"
{
    procedure Surface(): Integer
    begin
        exit(3);
    end;

    procedure Grow(var Size: Integer)
    begin
        Size := Size + 1;
    end;
}
"#,
    ),
    (
        "/ws/ShapeProbe.al",
        r#"codeunit 50402 "Shape Probe"
{
    procedure Areas(): Text
    var
        Sq: Codeunit "Square";
        Ci: Codeunit "Circle";
        S: Interface "Shape";
        Size: Integer;
    begin
        S := Sq;
        Size := 5;
        S.Grow(Size);
        Size := Measure(S, Size);
        S := Ci;
        exit(Format(S.Surface()) + '|' + Format(Size) + '|' + Format(Measure(S, 0)));
    end;

    local procedure Measure(Shape: Interface "Shape"; Size: Integer): Integer
    begin
        Shape.Grow(Size);
        exit(Size + Shape.Surface());
    end;

    procedure Unassigned(): Integer
    var
        S: Interface "Shape";
    begin
        exit(S.Surface());
    end;

    procedure UnassignedUnderAssertError()
    var
        S: Interface "Shape";
        Size: Integer;
    begin
        asserterror S.Grow(Size);
    end;
}
"#,
    ),
];

fn run(procedure: &str) -> Eval {
    let workspace = Arc::new(Workspace::new());
    for (path, source) in SOURCES {
        workspace
            .file_index
            .add_file(std::path::PathBuf::from(path), source.to_string());
    }
    let mut ctx = DispatchCtx::new_with_records(workspace, Default::default());
    dispatch_call(Some("Shape Probe"), procedure, vec![], &mut ctx)
}

#[test]
fn a_call_through_an_interface_runs_the_assigned_codeunit() {
    // Square doubles 5 to 10, Measure doubles 10 to 20 and adds 4. Circle
    // gives 3, and Measure(Circle, 0) is 0 + 1 + 3.
    match run("Areas") {
        Eval::Normal(Value::Text(text)) | Eval::Exit(Value::Text(text)) => {
            assert_eq!(text, "3|24|4")
        }
        other => panic!("expected the areas, got {other:?}"),
    }
}

#[test]
fn a_call_through_an_interface_with_no_codeunit_is_not_run_locally() {
    for procedure in ["Unassigned", "UnassignedUnderAssertError"] {
        match run(procedure) {
            Eval::Error(error) => {
                assert_eq!(
                    error.error_type.as_deref(),
                    Some(ERROR_TYPE_UNSUPPORTED),
                    "{procedure}: {}",
                    error.message
                );
                assert!(
                    error
                        .message
                        .contains("interface variable that holds no codeunit"),
                    "{procedure}: {}",
                    error.message
                );
            }
            other => panic!("{procedure}: expected the tagged gap, got {other:?}"),
        }
    }
}

/// Two codeunits with a global, an enum that implements the interface, and
/// the copies AL makes of an interface variable. The AL compiles with alc
/// 18.0.43.1464 at runtime 16.0.
const STATE: &[(&str, &str)] = &[
    (
        "/ws/Counting.al",
        r#"interface "Counting"
{
    procedure Inc();
    procedure Get(): Integer;
    procedure Kind(): Text;
}
"#,
    ),
    (
        "/ws/Named.al",
        r#"interface "Named"
{
    procedure Kind(): Text;
}
"#,
    ),
    (
        "/ws/Counter.al",
        r#"codeunit 50410 "Counter" implements "Counting", "Named"
{
    var
        N: Integer;

    procedure Inc()
    begin
        N += 1;
    end;

    procedure Get(): Integer
    begin
        exit(N);
    end;

    procedure Kind(): Text
    begin
        exit('counter');
    end;
}
"#,
    ),
    (
        "/ws/Other.al",
        r#"codeunit 50411 "Other" implements "Counting"
{
    var
        N: Integer;

    procedure Inc()
    begin
        N += 10;
    end;

    procedure Get(): Integer
    begin
        exit(N);
    end;

    procedure Kind(): Text
    begin
        exit('other');
    end;
}
"#,
    ),
    (
        "/ws/Kind.al",
        r#"enum 50412 "Kind" implements "Counting"
{
    value(0; A) { Implementation = "Counting" = "Counter"; }
    value(1; B) { Implementation = "Counting" = "Other"; }
}
"#,
    ),
    (
        "/ws/P.al",
        r#"codeunit 50413 "P"
{
    var
        G: Interface "Counting";

    procedure PickBoth(): Text
    var
        C: Codeunit "Counter";
        S: Interface "Counting";
    begin
        S := C;
        exit(Pick(S) + '|' + Pick(C));
    end;

    local procedure Pick(X: Interface "Counting"): Text
    begin
        exit('interface');
    end;

    local procedure Pick(X: Codeunit "Counter"): Text
    begin
        exit('codeunit');
    end;

    local procedure ReversePick(X: Codeunit "Counter"): Text
    begin
        exit('codeunit');
    end;

    local procedure ReversePick(X: Interface "Counting"): Text
    begin
        exit('interface');
    end;

    procedure PickCopies(): Text
    var
        C: Codeunit "Counter";
        S, T: Interface "Counting";
        Result: Text;
    begin
        S := C;
        T := S;
        G := T;
        Result := ReversePick(C) + '|' + ReversePick(T) + '|' + Pick(G);
        Clear(T);
        exit(Result + '|' + ReversePick(T));
    end;

    procedure PickParameters(): Text
    var
        C: Codeunit "Counter";
        D: Codeunit "Other";
        S: Interface "Counting";
    begin
        S := C;
        exit(Forward(C) + '|' + Forward(S) + '|' + ForwardVar(S) + '|' + Pick(S) + '|' + Pick(D));
    end;

    local procedure Forward(X: Interface "Counting"): Text
    begin
        exit(Pick(X));
    end;

    local procedure ForwardVar(var X: Interface "Counting"): Text
    begin
        exit(ReversePick(X));
    end;

    procedure PickReturns(): Text
    begin
        exit(Pick(AsInterface()) + '|' + ReversePick(AsNamedInterface()) + '|' + Pick(AsCodeunit()));
    end;

    local procedure AsInterface(): Interface "Counting"
    var
        C: Codeunit "Counter";
    begin
        exit(C);
    end;

    local procedure AsNamedInterface() Result: Interface "Counting"
    var
        C: Codeunit "Counter";
    begin
        Result := C;
    end;

    local procedure AsCodeunit(): Codeunit "Counter"
    var
        C: Codeunit "Counter";
    begin
        exit(C);
    end;

    procedure PickMembers(): Text
    var
        C: Codeunit "Counter";
        S: Interface "Counting";
        Counters: List of [Codeunit "Counter"];
        L: List of [Interface "Counting"];
        D: Dictionary of [Integer, Interface "Counting"];
        Result: Text;
    begin
        L.Add(C);
        D.Add(1, C);
        Counters.Add(C);
        foreach S in Counters do
            Result := Pick(S);
        exit(Result + '|' + Pick(L.Get(1)) + '|' + ReversePick(D.Get(1)));
    end;

    local procedure Which(X: Interface "Named"): Text
    begin
        exit('named');
    end;

    local procedure Which(X: Interface "Counting"): Text
    begin
        exit('counting');
    end;

    procedure PickInterfaces(): Text
    var
        C: Codeunit "Counter";
        S: Interface counting;
        N: Interface "Named";
    begin
        S := C;
        N := C;
        exit(Which(S) + '|' + Which(N) + '|' + Which(AsInterface()));
    end;

    procedure PickConverted()
    var
        D: Codeunit "Other";
    begin
        Which(D);
    end;

    procedure PickConvertedUnderAssertError()
    var
        D: Codeunit "Other";
    begin
        asserterror Which(D);
    end;

    procedure PickEnumUnderAssertError()
    begin
        asserterror Pick(Enum::"Kind"::B);
    end;

    procedure ListEnumUnderAssertError()
    var
        L: List of [Interface "Counting"];
    begin
        asserterror L.Add(Enum::"Kind"::A);
    end;

    procedure DictEnumUnderAssertError()
    var
        D: Dictionary of [Integer, Interface "Counting"];
    begin
        asserterror D.Set(1, Enum::"Kind"::A);
    end;

    procedure SharedBefore(): Integer
    var
        C: Codeunit "Counter";
        S: Interface "Counting";
    begin
        S := C;
        S.Inc();
        exit(C.Get());
    end;

    procedure SharedAfter(): Integer
    var
        C: Codeunit "Counter";
        S: Interface "Counting";
    begin
        C.Inc();
        S := C;
        S.Inc();
        exit(C.Get());
    end;

    procedure CodeunitCopyBefore(): Integer
    var
        C: Codeunit "Counter";
        D: Codeunit "Counter";
    begin
        D := C;
        D.Inc();
        exit(C.Get());
    end;

    procedure ByValue(): Integer
    var
        C: Codeunit "Counter";
        S: Interface "Counting";
    begin
        S := C;
        Bump(S);
        exit(S.Get());
    end;

    procedure ByValueFresh(): Integer
    var
        C: Codeunit "Counter";
    begin
        Bump(C);
        exit(C.Get());
    end;

    local procedure Bump(X: Interface "Counting")
    begin
        X.Inc();
    end;

    procedure VarReassign(): Text
    var
        C: Codeunit "Counter";
        S: Interface "Counting";
    begin
        S := C;
        Swap(S);
        exit(S.Kind());
    end;

    local procedure Swap(var X: Interface "Counting")
    var
        D: Codeunit "Other";
    begin
        X := D;
    end;

    procedure ValueReassign(): Text
    var
        C: Codeunit "Counter";
        S: Interface "Counting";
    begin
        S := C;
        SwapValue(S);
        exit(S.Kind());
    end;

    local procedure SwapValue(X: Interface "Counting")
    var
        D: Codeunit "Other";
    begin
        X := D;
    end;

    procedure Returned(): Text
    var
        S: Interface "Counting";
    begin
        S := Make();
        S.Inc();
        exit(S.Kind() + Format(S.Get()));
    end;

    local procedure Make(): Interface "Counting"
    var
        D: Codeunit "Other";
    begin
        D.Inc();
        exit(D);
    end;

    procedure GlobalIface(): Integer
    var
        C: Codeunit "Counter";
    begin
        G := C;
        UseGlobal();
        UseGlobal();
        exit(G.Get());
    end;

    local procedure UseGlobal()
    begin
        G.Inc();
    end;

    procedure Cleared(): Integer
    var
        C: Codeunit "Counter";
        S: Interface "Counting";
    begin
        S := C;
        S.Inc();
        Clear(S);
        exit(S.Get());
    end;

    procedure FromEnum(): Text
    var
        S: Interface "Counting";
    begin
        S := Enum::"Kind"::B;
        exit(S.Kind());
    end;

    procedure FromEnumVar(): Text
    var
        K: Enum "Kind";
        S: Interface "Counting";
    begin
        K := K::B;
        S := K;
        exit(S.Kind());
    end;

    procedure InList(): Integer
    var
        C: Codeunit "Counter";
        S: Interface "Counting";
        L: List of [Interface "Counting"];
    begin
        S := C;
        L.Add(S);
        L.Get(1).Inc();
        exit(S.Get());
    end;

    procedure InArray(): Integer
    var
        C: Codeunit "Counter";
        A: array[2] of Interface "Counting";
    begin
        A[1] := C;
        A[1].Inc();
        exit(A[1].Get());
    end;

    procedure IfaceToIface(): Integer
    var
        C: Codeunit "Counter";
        S: Interface "Counting";
        T: Interface "Counting";
    begin
        S := C;
        T := S;
        T.Inc();
        exit(S.Get());
    end;

    procedure NoParens(): Integer
    var
        C: Codeunit "Counter";
        S: Interface "Counting";
    begin
        S := C;
        S.Inc;
        exit(S.Get);
    end;

    procedure IsCheck(): Boolean
    var
        C: Codeunit "Counter";
        S: Interface "Counting";
    begin
        S := C;
        exit(S is "Counting");
    end;

    procedure UnassignedArg(): Integer
    var
        S: Interface "Counting";
    begin
        Bump(S);
        exit(1);
    end;

    procedure TwoRefs(): Text
    var
        C: Codeunit "Counter";
        S: Interface "Counting";
        T: Interface "Counting";
    begin
        S := C;
        T := C;
        S.Inc();
        T.Inc();
        exit(Format(C.Get()) + Format(S.Get()) + Format(T.Get()));
    end;

    procedure NamedReturn(): Text
    var
        S: Interface "Counting";
    begin
        S := MakeNamed();
        exit(S.Kind());
    end;

    local procedure MakeNamed() Made: Interface "Counting"
    var
        D: Codeunit "Other";
    begin
        Made := D;
    end;

    procedure ChainedOnReturned(): Text
    begin
        exit(Make().Kind());
    end;

    procedure ChainedOnUnassigned(): Text
    begin
        exit(MakeNothing().Kind());
    end;

    local procedure MakeNothing() Made: Interface "Counting"
    begin
    end;

    procedure ClearedCodeunit(): Integer
    var
        C: Codeunit "Counter";
        D: Codeunit "Counter";
    begin
        C.Inc();
        D := C;
        Clear(D);
        D.Inc();
        D.Inc();
        exit(C.Get() * 10 + D.Get());
    end;

    procedure ReassignedKeepsFirst(): Text
    var
        C: Codeunit "Counter";
        D: Codeunit "Other";
        S: Interface "Counting";
    begin
        S := C;
        S.Inc();
        S := D;
        S.Inc();
        exit(Format(C.Get()) + '|' + Format(D.Get()) + '|' + S.Kind());
    end;

    procedure ClearedUnderAssertError()
    var
        C: Codeunit "Counter";
        S: Interface "Counting";
    begin
        S := C;
        Clear(S);
        asserterror S.Inc();
    end;

    procedure EnumArgument(): Integer
    begin
        Bump(Enum::"Kind"::B);
        exit(1);
    end;

    procedure EnumVariableArgument(): Integer
    var
        K: Enum "Kind";
    begin
        K := K::B;
        Bump(K);
        exit(1);
    end;

    procedure EnumArgumentUnderAssertError()
    begin
        asserterror Bump(Enum::"Kind"::B);
    end;

    procedure EnumReturned(): Text
    begin
        exit(MakeFromEnum().Kind());
    end;

    local procedure MakeFromEnum(): Interface "Counting"
    begin
        exit(Enum::"Kind"::B);
    end;

    procedure EnumNamedReturn(): Text
    begin
        exit(MakeNamedFromEnum().Kind());
    end;

    local procedure MakeNamedFromEnum() Made: Interface "Counting"
    begin
        Made := Enum::"Kind"::B;
    end;

    procedure FromEnumUnderAssertError()
    var
        S: Interface "Counting";
    begin
        asserterror S := Enum::"Kind"::B;
    end;
}
"#,
    ),
];

fn state_call(procedure: &str, args: Vec<Value>) -> Eval {
    let workspace = Arc::new(Workspace::new());
    for (path, source) in STATE {
        workspace
            .file_index
            .add_file(std::path::PathBuf::from(path), source.to_string());
    }
    let mut ctx = DispatchCtx::new_with_records(workspace, Default::default());
    dispatch_call(Some("P"), procedure, args, &mut ctx)
}

fn state(procedure: &str) -> Eval {
    state_call(procedure, vec![])
}

fn value(procedure: &str) -> Value {
    match state(procedure) {
        Eval::Normal(value) | Eval::Exit(value) => value,
        other => panic!("{procedure}: expected a value, got {other:?}"),
    }
}

/// The message of the tagged gap `procedure` ends in.
fn gap(procedure: &str) -> String {
    match state(procedure) {
        Eval::Error(error) => {
            assert_eq!(
                error.error_type.as_deref(),
                Some(ERROR_TYPE_UNSUPPORTED),
                "{procedure}: {}",
                error.message
            );
            error.message
        }
        other => panic!("{procedure}: expected the tagged gap, got {other:?}"),
    }
}

/// An interface variable and the codeunit variable assigned to it are one
/// instance, whether the assignment comes before or after the first call.
/// This follows the rule the runtime already had for a codeunit copied
/// after its first call. No server row measures it.
#[test]
fn an_interface_shares_the_instance_of_the_codeunit_assigned_to_it() {
    assert_eq!(value("SharedBefore"), Value::Integer(1));
    assert_eq!(value("SharedAfter"), Value::Integer(2));
    assert_eq!(value("TwoRefs"), Value::Text("222".into()));
    assert_eq!(value("IfaceToIface"), Value::Integer(1));
    assert_eq!(value("InList"), Value::Integer(1));
    assert_eq!(value("GlobalIface"), Value::Integer(2));
    assert_eq!(value("NoParens"), Value::Integer(1));
    // Counter took one call and Other one: the second assignment replaces
    // what the interface holds and leaves the first codeunit as it was.
    assert_eq!(
        value("ReassignedKeepsFirst"),
        Value::Text("1|10|other".into())
    );
}

/// A codeunit variable copied before its first call shares its instance
/// with the copy, the same as one copied after it.
#[test]
fn a_codeunit_copied_before_its_first_call_shares_its_instance() {
    assert_eq!(value("CodeunitCopyBefore"), Value::Integer(1));
    // Clear gives the copy a new instance and leaves the original's count.
    assert_eq!(value("ClearedCodeunit"), Value::Integer(12));
}

#[test]
fn overloads_distinguish_an_interface_from_its_codeunit() {
    assert_eq!(value("PickBoth"), Value::Text("interface|codeunit".into()));
}

#[test]
fn overloads_use_the_declared_type_of_copies_parameters_and_returns() {
    for (procedure, expected) in [
        ("PickCopies", "codeunit|interface|interface|interface"),
        (
            "PickParameters",
            "interface|interface|interface|interface|interface",
        ),
        ("PickReturns", "interface|interface|codeunit"),
        ("PickMembers", "interface|interface|interface"),
        ("PickInterfaces", "counting|named|counting"),
    ] {
        assert_eq!(
            value(procedure),
            Value::Text(expected.into()),
            "{procedure}"
        );
    }
}

/// Only Counting accepts Other in alc. Without checking which interfaces a
/// codeunit implements, the runtime cannot tell which conversion applies.
#[test]
fn competing_interface_conversions_are_not_chosen_by_source_order() {
    for procedure in ["PickConverted", "PickConvertedUnderAssertError"] {
        let message = gap(procedure);
        assert!(
            message.contains("overloads of 'Which'"),
            "{procedure}: {message}"
        );
    }
    // Counter implements both interfaces. alc rejects Which(C) with
    // AL0196, so exercise that call without putting invalid AL in STATE.
    let result = state_call("Which", vec![value("AsCodeunit")]);
    assert!(
        matches!(&result, Eval::Error(error)
        if error.error_type.as_deref() == Some(ERROR_TYPE_UNSUPPORTED)
            && error.message.contains("overloads of 'Which'")),
        "{result:?}"
    );
}

#[test]
fn an_interface_parameter_shares_the_instance_and_only_var_rebinds_the_caller() {
    assert_eq!(value("ByValue"), Value::Integer(1));
    assert_eq!(value("ByValueFresh"), Value::Integer(1));
    assert_eq!(value("VarReassign"), Value::Text("other".into()));
    assert_eq!(value("ValueReassign"), Value::Text("counter".into()));
}

#[test]
fn a_procedure_returns_the_codeunit_an_interface_holds() {
    // Other counts in tens: one call in Make, one through the interface.
    assert_eq!(value("Returned"), Value::Text("other20".into()));
    assert_eq!(value("NamedReturn"), Value::Text("other".into()));
    assert_eq!(value("ChainedOnReturned"), Value::Text("other".into()));
}

#[test]
fn a_cleared_interface_holds_no_codeunit() {
    for procedure in ["Cleared", "ClearedUnderAssertError", "UnassignedArg"] {
        let message = gap(procedure);
        assert!(
            message.contains("interface variable that holds no codeunit"),
            "{procedure}: {message}"
        );
    }
    gap("ChainedOnUnassigned");
}

#[test]
fn an_enum_assigned_to_an_interface_is_not_run_locally() {
    for procedure in ["FromEnum", "FromEnumVar", "FromEnumUnderAssertError"] {
        let message = gap(procedure);
        assert!(
            message.contains("to the interface variable 'S'"),
            "{procedure}: {message}"
        );
    }
}

#[test]
fn an_enum_passed_or_returned_as_an_interface_is_not_run_locally() {
    assert!(gap("PickEnumUnderAssertError").contains("interface parameter"));
    for procedure in ["ListEnumUnderAssertError", "DictEnumUnderAssertError"] {
        assert!(gap(procedure).contains("collection of Interface"));
    }
    for procedure in [
        "EnumArgument",
        "EnumVariableArgument",
        "EnumArgumentUnderAssertError",
    ] {
        let message = gap(procedure);
        assert!(
            message.contains("for the interface parameter 'X'"),
            "{procedure}: {message}"
        );
    }
    assert!(gap("EnumReturned").contains("returns as an interface"));
    assert!(gap("EnumNamedReturn").contains("to the interface variable 'Made'"));
}

#[test]
fn an_array_of_interfaces_and_the_is_operator_are_not_run_locally() {
    gap("InArray");
    assert!(gap("IsCheck").contains("`is`"));
}
