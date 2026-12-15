//! Renames of names whose letter case is outside ASCII. Every source was
//! compiled with `alc` before and after the edit the test expects.

use super::test_support::Project;
use super::RenameError;

const LIBRARY: &str = r#"codeunit 50100 Library
{
    procedure "Über"()
    begin
    end;

    procedure First()
    begin
        /* 😀é */ "über"();
        ÜBER();
        if true then "übeR"();
    end;
}
"#;

const CALLER: &str = r#"codeunit 50101 Caller
{
    procedure Second()
    var
        Library: Codeunit Library;
    begin
        Library."über"();
        Library.ÜBER;
    end;
}
"#;

#[test]
fn every_spelling_of_the_name_is_renamed_with_exact_columns() {
    let project = Project::new(&[LIBRARY, CALLER]);
    let renamed = |text: &str| {
        ["\"Über\"", "\"über\"", "\"übeR\"", "ÜBER"]
            .iter()
            .fold(text.to_string(), |text, old| {
                text.replace(
                    old,
                    if old.starts_with('"') {
                        "\"Post\""
                    } else {
                        "Post"
                    },
                )
            })
    };
    assert_eq!(
        project.rename("\"Über\"", "Post").unwrap().unwrap(),
        [renamed(LIBRARY), renamed(CALLER)]
    );
    assert_eq!(
        project.references("\"Über\""),
        [
            "\"Über\"",
            "\"über\"",
            "ÜBER",
            "\"übeR\"",
            "\"über\"",
            "ÜBER"
        ]
    );
}

#[test]
fn a_rename_started_at_a_call_in_another_spelling_finds_the_declaration() {
    let project = Project::new(&[LIBRARY]);
    let text = &project.rename("\"über\"()", "Post").unwrap().unwrap()[0];
    assert!(text.contains("procedure \"Post\"()"), "{text}");
}

/// `İ` and `i`, `ß` and `ẞ` and `K` and the Kelvin sign are different names.
#[test]
fn names_the_compiler_keeps_apart_are_left_alone() {
    for (old, other) in [
        ("Wİ", "Wi"),
        ("Wı", "WI"),
        ("Wß", "Wẞ"),
        ("W\u{212a}", "Wk"),
    ] {
        let source = format!(
            "codeunit 50100 C\n{{\n    procedure \"{old}\"()\n    begin\n    end;\n\n    \
             procedure \"{other}\"()\n    begin\n        \"{old}\"();\n        \"{other}\"();\n    \
             end;\n}}\n"
        );
        let project = Project::new(&[&source]);
        assert_eq!(
            project
                .rename(&format!("\"{old}\""), "Post")
                .unwrap()
                .unwrap(),
            [source.replace(old, "Post")]
        );
    }
}

/// `ⱥ` takes one byte more in UTF-8 than `Ⱥ`.
#[test]
fn spellings_of_different_byte_length_are_one_name() {
    let source = "codeunit 50100 C\n{\n    procedure Ⱥb()\n    begin\n        ⱥB();\n    end;\n}\n";
    let project = Project::new(&[source]);
    assert_eq!(
        project.rename("Ⱥb", "Post").unwrap().unwrap(),
        [source.replace("Ⱥb", "Post").replace("ⱥB", "Post")]
    );
}

#[test]
fn a_new_name_taken_in_another_spelling_is_refused() {
    let project = Project::new(&[LIBRARY]);
    let refused = project.rename("First()", "übER");
    assert!(
        matches!(refused, Err(ref error) if !matches!(error, RenameError::State(_))),
        "{refused:?}"
    );
}

/// The local takes over the two bare uses of the global.
#[test]
fn a_rename_that_hides_a_name_in_another_spelling_is_refused() {
    let source = r#"codeunit 50100 C
{
    procedure Compute()
    var
        Count: Integer;
    begin
        Count := 1;
        "ümsatz" := Count;
    end;

    var
        "Ümsatz": Integer;
}
"#;
    let refused = Project::new(&[source]).rename("Count", "ÜMSATZ");
    assert!(
        matches!(refused, Err(RenameError::ChangedMeaning { .. })),
        "{refused:?}"
    );
}

#[test]
fn a_change_of_letter_case_alone_is_a_rename() {
    let project = Project::new(&[LIBRARY]);
    let text = &project.rename("\"Über\"", "ÜBER").unwrap().unwrap()[0];
    assert!(text.contains("procedure \"ÜBER\"()"), "{text}");
}
