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
