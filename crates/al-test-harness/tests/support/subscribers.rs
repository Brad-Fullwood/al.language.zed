//! The same compiler-checked AL workspace for editor and CLI event queries.
use std::fmt::Write;
use std::fs;

pub const LISTENERS: &str = "Listeners.Codeunit.al";
pub const ENTRY: &str = "Entry.Table.al";

pub const TABLE_HANDLERS: &[(&str, &str)] = &[
    ("ByName", r#"Database::"Produce Entry""#),
    ("ById", "50112"),
    ("Qualified", r#"Database::Harvest.Test."Produce Entry""#),
    (
        "Commented",
        r#"/* old name, old number */ Database::"Produce Entry""#,
    ),
    ("Infix", r#"Database:: /* ignore (x), */ "Produce Entry""#),
    (
        "LineBreak",
        "// used for sync, not sales\n        Database::\"Produce Entry\"",
    ),
    ("Folded", r#"DATABASE::"produce entry""#),
    ("Paused", r#"Database::"Produce Entry" /* before, now */"#),
];

pub fn project() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path();
    fs::copy(
        al_test_harness::test_project_dir().join("app.json"),
        dir.join("app.json"),
    )
    .unwrap();
    fs::write(
        dir.join(ENTRY),
        r#"namespace Harvest.Test;
table 50112 "Produce Entry"
{
    DataClassification = CustomerContent;
    fields { field(1; "Entry No."; Integer) { DataClassification = CustomerContent; } }
    keys { key(PK; "Entry No.") { Clustered = true; } }
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("Dispatcher.Codeunit.al"),
        r#"namespace Harvest.Test;
codeunit 50113 "Delivery, Hub"
{
    [IntegrationEvent(false, false)]
    local procedure "On Year's End"()
    begin
    end;

    [NonDebuggable]
    [internalEvent(false)]
    local procedure OnDeliveryPlanned()
    begin
    end;
}
"#,
    )
    .unwrap();
    let mut text =
        String::from("namespace Harvest.Test;\ncodeunit 50114 \"Produce Listeners\"\n{\n");
    for &(method, target) in TABLE_HANDLERS {
        let event = if method == "Folded" {
            "OnAfterModifyEvent"
        } else {
            "'OnAfterModifyEvent'"
        };
        writeln!(
            text,
            "    [EventSubscriber(ObjectType::Table, {target}, {event}, '', false, false)]
    local procedure {method}()
    begin
        Commit();
    end;
"
        )
        .unwrap();
    }
    for (method, target) in [
        ("DispatchByName", r#"Codeunit::"Delivery, Hub""#),
        ("DispatchById", "50113"),
        (
            "DispatchQualified",
            r#"Codeunit::Harvest.Test."Delivery, Hub""#,
        ),
        (
            "DispatchInfix",
            r#"Codeunit::/*before, after*/ "Delivery, Hub""#,
        ),
    ] {
        writeln!(text, "    [EventSubscriber(ObjectType::Codeunit, {target}, 'On Year''s End', '', false, false)]
    local procedure {method}()
    begin
    end;
").unwrap();
    }
    text.push_str(
        "    [EventSubscriber(ObjectType::Codeunit, 50113, 'OnDeliveryPlanned', '', false, false)]
    local procedure PlanDelivery()
    begin
    end;
}
",
    );
    fs::write(dir.join(LISTENERS), text).unwrap();
    project
}
