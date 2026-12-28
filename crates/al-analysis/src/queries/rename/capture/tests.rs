//! Each source here compiles with the Microsoft compiler, and the refused
//! renames give code that fails there or runs differently.

use url::Url;

use super::super::{rename, RenameError};
use crate::queries::{Position, WorkspaceEdit};
use al_workspace::Workspace;

const TABLE: &str = r#"table 50100 Item
{
    fields
    {
        field(1; Code; Code[20]) { }
        field(2; Amount; Integer) { }
    }
    keys { key(PK; Code) { } }
    procedure Refresh() begin end;
}
"#;

/// Renames the name at `needle` in the first of `files`.
fn rename_at(
    files: &[&str],
    needle: &str,
    new_name: &str,
) -> Result<Option<WorkspaceEdit>, RenameError> {
    let workspace = Workspace::new();
    let uris: Vec<Url> = (0..files.len())
        .map(|index| {
            let path = if cfg!(windows) {
                format!("C:\\test\\File{index}.al")
            } else {
                format!("/test/File{index}.al")
            };
            Url::from_file_path(path).unwrap()
        })
        .collect();
    for (uri, text) in uris.iter().zip(files) {
        workspace
            .documents
            .open(uri.clone(), (*text).to_string())
            .unwrap();
        workspace
            .file_index
            .add_file(uri.to_file_path().unwrap(), (*text).to_string());
    }
    let offset = files[0].find(needle).expect("needle is in the source");
    let before = &files[0][..offset];
    let position = Position {
        line: before.matches('\n').count() as u32,
        character: before.rsplit('\n').next().unwrap().encode_utf16().count() as u32,
    };
    rename(&workspace, &uris[0], position, new_name)
}

#[track_caller]
fn refused(files: &[&str], needle: &str, new_name: &str, expected: &str) {
    match rename_at(files, needle, new_name) {
        Err(error @ (RenameError::ChangedMeaning { .. } | RenameError::Collision { .. })) => {
            let message = error.to_string();
            assert!(message.contains(expected), "{message}");
        }
        other => panic!("'{needle}' to '{new_name}' must be refused: {other:?}"),
    }
}

#[track_caller]
fn renamed(files: &[&str], needle: &str, new_name: &str, edits: usize) {
    let edit = rename_at(files, needle, new_name)
        .unwrap_or_else(|error| panic!("'{needle}' to '{new_name}': {error}"))
        .expect("rename returns edits");
    let count: usize = edit.changes.iter().map(|(_, edits)| edits.len()).sum();
    assert_eq!(count, edits, "{edit:?}");
}

/// The rename that turned a test's total from 42 into 2: `Counter := Z + 2`
/// became `Z := Z + 2`, which reads the new local.
const PROBE: &str = r#"codeunit 50110 Probe
{
    Subtype = Test;
    var
        Z: Integer;
        Unused: Integer;

    local procedure SetGlobal()
    begin
        Z := 40;
    end;

    [Test]
    procedure VerifyTotal()
    var
        Counter: Integer;
    begin
        SetGlobal();
        Counter := Z + 2;
        if Counter <> 42 then
            Error('Expected 42, got %1', Counter);
    end;
}
"#;

#[test]
fn a_local_does_not_take_the_name_of_a_global_that_its_procedure_uses() {
    for new_name in ["Z", "z", "\"Z\""] {
        refused(&[PROBE], "Counter: Integer", new_name, "File0.al:19");
        refused(&[PROBE], "Counter <> 42", new_name, "the renamed 'Counter'");
    }
    renamed(&[PROBE], "Counter: Integer", "Unused", 4);
    renamed(&[PROBE], "Counter: Integer", "Total", 4);
    renamed(&[PROBE], "Counter: Integer", "COUNTER", 4);
}

#[test]
fn a_quoted_global_is_captured_too() {
    let source = PROBE.replace('Z', "\"My Total\"");
    refused(&[&source], "Counter: Integer", "My Total", "File0.al:19");
}

#[test]
fn a_global_does_not_take_the_name_of_a_local_where_it_is_used() {
    refused(
        &[PROBE],
        "Z: Integer",
        "Counter",
        "the local variable 'Counter'",
    );
    renamed(&[PROBE], "Z: Integer", "Total", 3);
    // `SetGlobal` has no `Counter`, but the rename also edits `VerifyTotal`.
    refused(&[PROBE], "Z := 40", "Counter", "File0.al:19");
}

#[test]
fn a_global_does_not_take_the_name_of_another_member() {
    refused(
        &[PROBE],
        "Z: Integer",
        "unused",
        "already a global variable",
    );
    refused(&[PROBE], "Z: Integer", "SetGlobal", "already a procedure");
    refused(
        &[PROBE],
        "SetGlobal()\n    begin",
        "Unused",
        "already a global variable",
    );
}

const RETURN_VALUE: &str = r#"codeunit 50100 Sums
{
    var
        Extra: Integer;

    procedure Foo(First: Integer) Res: Integer
    var
        Counter: Integer;
    begin
        Counter := First;
        Res := Counter + Extra;
    end;

    procedure Bar() Res: Integer
    begin
        Res := 1;
    end;
}
"#;

#[test]
fn a_named_return_value_is_a_variable_of_its_procedure() {
    refused(
        &[RETURN_VALUE],
        "Counter: Integer",
        "Res",
        "already a return value",
    );
    refused(
        &[RETURN_VALUE],
        "First: Integer",
        "res",
        "already a return value",
    );
    refused(
        &[RETURN_VALUE],
        "Res: Integer",
        "Counter",
        "already a local variable",
    );
    refused(&[RETURN_VALUE], "Res: Integer", "Extra", "File0.al:11");
    refused(
        &[RETURN_VALUE],
        "Extra: Integer",
        "Res",
        "the return value 'Res'",
    );
    renamed(&[RETURN_VALUE], "Res: Integer", "Total", 2);
    renamed(&[RETURN_VALUE], "Res := Counter", "Total", 2);
}

#[test]
fn a_call_skips_variables() {
    let source = r#"codeunit 50100 P
{
    trigger OnRun()
    var
        Counter: Integer;
    begin
        Counter := 1;
        Post();
        Message('%1', Counter);
    end;

    procedure Post() begin end;

    procedure Total(): Integer
    var
        Sum: Integer;
    begin
        Sum := Post2;
        exit(Sum);
    end;

    procedure Post2(): Integer begin end;
}
"#;
    renamed(&[source], "Counter: Integer", "Post", 3);
    renamed(&[source], "Counter: Integer", "Message", 3);
    renamed(&[source], "Post() begin", "Counter", 2);
    // Without parentheses the variable comes first.
    refused(&[source], "Sum: Integer", "Post2", "the renamed 'Sum'");
    refused(
        &[source],
        "Post2(): Integer",
        "Sum",
        "the local variable 'Sum'",
    );
    // A procedure of the object comes before the system function.
    refused(&[source], "Post() begin", "Message", "the renamed 'Post'");
}

#[test]
fn a_keyword_that_names_an_object_type_is_captured() {
    let source = "codeunit 50100 P\n{\n    trigger OnRun()\n    var\n        Counter: Integer;\n    begin\n        Counter := 1;\n        Report.Run(Counter);\n    end;\n}\n";
    refused(&[source], "Counter: Integer", "Report", "File0.al:8");
}

#[test]
fn an_index_and_a_loop_variable_are_uses() {
    let source = r#"codeunit 50100 P
{
    var
        I: Integer;
        J: Integer;

    trigger OnRun()
    var
        Counter: Integer;
        Values: array[5] of Integer;
    begin
        for J := 1 to 5 do
            Counter += Values[I];
    end;
}
"#;
    refused(&[source], "Counter: Integer", "I", "File0.al:13");
    refused(&[source], "Counter: Integer", "J", "File0.al:12");
    refused(&[source], "I: Integer", "Counter", "File0.al:13");
    refused(&[source], "J: Integer", "Counter", "File0.al:12");
}

#[test]
fn members_types_and_field_arguments_are_not_captured() {
    let source = r#"codeunit 50100 P
{
    trigger OnRun()
    var
        Counter: Integer;
        Entry: Record Item;
    begin
        Counter := Entry.Amount;
        Entry.SetRange(Amount, Counter);
        Entry.CalcSums(Amount);
        Entry.Amount := Counter;
        Counter := Database::Item;
    end;
}
"#;
    renamed(&[source, TABLE], "Counter: Integer", "Amount", 5);
    renamed(&[source, TABLE], "Counter: Integer", "Item", 5);
}

#[test]
fn nested_with_records_keep_their_lookup_order_across_files() {
    let tables = r#"table 50100 OuterTab
{
    fields { field(1; "Old Value"; Integer) {} }
}
table 50101 InnerTab
{
    fields { field(1; Taken; Integer) {} }
}"#;
    let caller = r#"codeunit 50103 Caller
{
    procedure Test()
    var
        A: Record OuterTab;
        B: Record InnerTab;
    begin
        with A do
            with B do begin
                "Old Value" := 3;
                Taken := 4;
            end;
    end;
}"#;
    // Either rename would redirect the first assignment to B.
    refused(
        &[tables, caller],
        "\"Old Value\"",
        "Taken",
        "a member of 'B'",
    );
    refused(
        &[tables, caller],
        "Taken",
        "Old Value",
        "the renamed 'Taken'",
    );

    let namespaced = format!("namespace Demo;\n{tables}");
    let typed =
        format!("namespace Demo;\n{caller}").replace("Record InnerTab", "Record Demo.InnerTab");
    refused(
        &[&namespaced, &typed],
        "Taken",
        "Old Value",
        "the renamed 'Taken'",
    );
    let qualified = typed.replace("\"Old Value\"", "A.\"Old Value\"");
    renamed(&[&namespaced, &qualified], "Taken", "Old Value", 2);

    // Another namespace can export an identically named table and field.
    let other = "namespace Other; table 50102 InnerTab { fields { field(1; Taken; Integer) {} } }";
    let unrelated = typed.replace("Demo.InnerTab", "Other.InnerTab");
    renamed(&[&namespaced, &unrelated, other], "Taken", "Old Value", 1);

    // Explicitly naming A keeps both assignments unambiguous.
    let qualified = caller.replace("\"Old Value\"", "A.\"Old Value\"");
    renamed(&[tables, &qualified], "\"Old Value\"", "Taken", 2);
    renamed(&[tables, &qualified], "Taken", "Old Value", 2);
}

#[test]
fn a_record_in_with_comes_before_a_local() {
    let source = r#"codeunit 50100 P
{
    trigger OnRun()
    var
        Counter: Integer;
        Entry: Record Item;
    begin
        with Entry do
            Amount := Counter;
    end;

    procedure Other()
    var
        Total: Integer;
        Entry: Record Item;
    begin
        Total := 1;
        with Entry do
            Amount := 2;
    end;
}
"#;
    refused(
        &[source, TABLE],
        "Counter: Integer",
        "Amount",
        "a member of 'Entry'",
    );
    // `Amount` in the `with` body stays the field.
    renamed(&[source, TABLE], "Total: Integer", "Amount", 2);
}

#[test]
fn a_global_gives_way_to_the_record_of_a_page() {
    let page = r#"page 50100 "Item Card"
{
    SourceTable = Item;
    var
        Counter: Integer;

    trigger OnOpenPage()
    begin
        Counter := 1;
    end;

    procedure Other()
    var
        Total: Integer;
    begin
        Total := Amount;
    end;
}
"#;
    refused(
        &[page, TABLE],
        "Counter: Integer",
        "Amount",
        "a member of table 'Item'",
    );
    refused(&[page, TABLE], "Total: Integer", "Amount", "File0.al:16");
    renamed(&[page, TABLE], "Counter: Integer", "Total", 2);

    let extension = r#"pageextension 50101 "Item Card Ext" extends "Item Card"
{
    var
        Extra: Integer;

    procedure Count2()
    begin
        Extra := 1;
    end;
}
"#;
    refused(
        &[extension, page, TABLE],
        "Extra: Integer",
        "Amount",
        "a member of table 'Item'",
    );
}

#[test]
fn a_report_data_item_and_table_no_are_implicit_records() {
    let report = r#"report 50100 R
{
    dataset
    {
        dataitem(Items; Item)
        {
            trigger OnAfterGetRecord()
            begin
                Counter += 1;
            end;
        }
    }
    var
        Counter: Integer;
}
"#;
    refused(
        &[report, TABLE],
        "Counter: Integer",
        "Amount",
        "a member of table 'Item'",
    );

    let codeunit = r#"codeunit 50100 P
{
    TableNo = Item;
    var
        Counter: Integer;
        Other: Integer;

    trigger OnRun()
    begin
        Counter := 1;
    end;

    procedure Plain()
    begin
        Other := 1;
    end;
}
"#;
    refused(
        &[codeunit, TABLE],
        "Counter: Integer",
        "Amount",
        "a member of table 'Item'",
    );
    renamed(&[codeunit, TABLE], "Other: Integer", "Amount", 2);
}

#[test]
fn a_table_field_gives_way_to_a_global_of_the_table() {
    let table = r#"table 50100 Item
{
    fields
    {
        field(1; Code; Code[20]) { }
        field(2; Amount; Integer) { }
    }
    keys { key(PK; Code) { } }

    var
        Total: Integer;
        Unused: Integer;

    procedure Add()
    var
        Extra: Integer;
    begin
        Total := Amount + Extra;
    end;
}
"#;
    refused(
        &[table],
        "Amount; Integer",
        "Total",
        "the global variable 'Total'",
    );
    refused(
        &[table],
        "Amount; Integer",
        "Extra",
        "the local variable 'Extra'",
    );
    refused(&[table], "Amount; Integer", "Code", "already a field");
    refused(&[table], "Total: Integer", "Amount", "the renamed 'Total'");
    refused(&[table], "Extra: Integer", "Amount", "the renamed 'Extra'");
    renamed(&[table], "Amount; Integer", "Quantity", 2);
}

#[test]
fn a_renamed_field_does_not_take_over_a_global_of_a_page() {
    let page = r#"page 50100 "Item Card"
{
    SourceTable = Item;
    var
        Counter: Integer;

    trigger OnOpenPage()
    begin
        Counter := 1;
    end;
}
"#;
    refused(&[TABLE, page], "Amount; Integer", "Counter", "File1.al:9");
    refused(&[TABLE, page], "Refresh()", "Counter", "File1.al:9");
}
