use super::super::test_support::Project;
use super::super::RenameError;

/// Two tests share `MyMessage`, and a message has the same text. Microsoft's
/// compiler accepts this source.
const DEMO: &str = r#"codeunit 50104 HandlerDemo
{
    Subtype = Test;

    [Test]
    [HandlerFunctions('MyMessage')]
    procedure First()
    begin
        Message('MyMessage');
    end;

    [Test]
    [HandlerFunctions('It''s OK,mymessage,My Confirm')]
    procedure Second()
    begin
        Message('Test');
    end;

    [MessageHandler]
    procedure MyMessage(Msg: Text[1024])
    begin
    end;

    [ConfirmHandler]
    procedure "My Confirm"(Question: Text[1024]; var Reply: Boolean)
    begin
    end;

    [MessageHandler]
    procedure "It's OK"(Msg: Text[1024])
    begin
    end;
}
"#;

/// A codeunit with a handler of the same name, in a file of its own.
const OTHER: &str = r#"codeunit 50105 Other
{
    Subtype = Test;

    [Test]
    [HandlerFunctions('MyMessage')]
    procedure Third()
    begin
        Message('Test');
    end;

    [MessageHandler]
    procedure MyMessage(Msg: Text[1024])
    begin
    end;
}
"#;

fn renamed(files: &[&str], needle: &str, new_name: &str) -> Vec<String> {
    Project::new(files)
        .rename(needle, new_name)
        .unwrap()
        .expect("the rename has edits")
}

#[test]
fn a_handler_is_renamed_in_every_list_of_its_codeunit() {
    let texts = renamed(&[DEMO, OTHER], "MyMessage(Msg", "HandleTest");
    let expected = DEMO
        .replace(
            "[HandlerFunctions('MyMessage')]",
            "[HandlerFunctions('HandleTest')]",
        )
        .replace("OK,mymessage,My", "OK,HandleTest,My")
        .replace("procedure MyMessage(", "procedure HandleTest(");
    assert_eq!(texts[0], expected);
    assert_eq!(texts[1], OTHER, "the handler of another codeunit");
}

#[test]
fn a_handler_list_binds_to_its_codeunit_and_not_to_its_file() {
    let both = format!("{OTHER}{DEMO}");
    let texts = renamed(&[&both], "MyMessage(Msg", "HandleTest");
    assert!(texts[0].ends_with(DEMO), "{}", texts[0]);
    assert_eq!(texts[0].matches("HandleTest").count(), 2, "{}", texts[0]);
}

#[test]
fn a_handler_list_spells_the_name_without_double_quotes() {
    let texts = renamed(&[DEMO], "\"My Confirm\"", "Say 'Yes'");
    assert!(texts[0].contains("('It''s OK,mymessage,Say ''Yes''')"));
    assert!(texts[0].contains("procedure \"Say 'Yes'\"("));

    let texts = renamed(&[DEMO], "\"It's OK\"", "Fine");
    assert!(texts[0].contains("('Fine,mymessage,My Confirm')"));
}

/// The test runner reads a list with spaces, which the compiler refuses.
#[test]
fn spaces_around_a_listed_name_stay() {
    let spaced = DEMO.replace("OK,mymessage,My", "OK, mymessage , My");
    let texts = renamed(&[&spaced], "MyMessage(Msg", "HandleTest");
    assert!(texts[0].contains("OK, HandleTest , My"), "{}", texts[0]);
}

#[test]
fn a_comma_in_the_name_of_a_listed_handler_is_refused() {
    let project = Project::new(&[DEMO]);
    let error = project.rename("MyMessage(Msg", "A,B").unwrap_err();
    assert!(
        matches!(error, RenameError::HandlerListComma { .. }),
        "{error}"
    );
    assert!(project.rename("First()", "A,B").unwrap().is_some());
}

#[test]
fn an_overload_without_a_handler_attribute_is_not_the_listed_procedure() {
    let source = OTHER.replace(
        "    [MessageHandler]",
        "    procedure MyMessage(Number: Integer)\n    begin\n    end;\n\n    [MessageHandler]",
    );
    let texts = renamed(&[&source], "MyMessage(Number", "Plain");
    assert!(texts[0].contains("[HandlerFunctions('MyMessage')]"));
}

#[test]
fn references_of_a_handler_include_the_lists() {
    let project = Project::new(&[DEMO, OTHER]);
    let mut found = project.references("MyMessage(Msg");
    found.sort();
    assert_eq!(found, ["MyMessage", "MyMessage", "mymessage"]);
}

#[test]
fn a_list_entry_starts_the_same_rename_and_references_as_its_local_handler() {
    let source = DEMO
        .replace("OK,mymessage,My", "OK, mymessage , My")
        .replace("procedure MyMessage", "local procedure MyMessage");
    let both = format!("{source}{OTHER}");
    let project = Project::new(&[&both, OTHER]);
    let entry = "message , My";
    assert_eq!(
        project.references(entry),
        project.references("MyMessage(Msg")
    );
    let texts = renamed(&[&both, OTHER], entry, "HandleTest");
    let expected = source
        .replace("('MyMessage')]", "('HandleTest')]")
        .replace(" mymessage ,", " HandleTest ,")
        .replace("procedure MyMessage(", "procedure HandleTest(");
    assert_eq!(texts, [format!("{expected}{OTHER}"), OTHER.to_string()]);
    assert!(matches!(
        project.rename(entry, "A,B"),
        Err(RenameError::HandlerListComma { .. })
    ));
}

#[test]
fn list_separators_unresolved_names_and_message_text_cannot_start_a_rename() {
    let source = DEMO.replace("OK,mymessage", "OK, Missing , mymessage");
    let project = Project::new(&[&source, OTHER]);
    for needle in [
        ", Missing",
        " Missing",
        "Missing",
        " , mymessage",
        "MyMessage');",
    ] {
        assert!(project.references(needle).is_empty(), "{needle}");
        assert!(
            project.rename(needle, "Changed").unwrap().is_none(),
            "{needle}"
        );
    }
}

#[test]
fn two_handler_overloads_cannot_claim_the_same_list_entry() {
    let source = DEMO.replace("\"My Confirm\"(", "MyMessage(");
    let project = Project::new(&[&source, OTHER]);
    let entry = "mymessage,";
    assert!(project.references(entry).is_empty());
    assert!(project.rename(entry, "Changed").unwrap().is_none());
    for declaration in ["MyMessage(Msg", "MyMessage(Question"] {
        assert_eq!(project.references(declaration), ["MyMessage"]);
        assert!(matches!(
            project.rename(declaration, "Changed"),
            Err(RenameError::UnresolvedCall { .. })
        ));
    }
}

#[test]
fn prepare_selects_only_the_escaped_entry_in_utf16() {
    use crate::queries::{rename::prepare_rename_checked, Position, Range};
    use al_workspace::Workspace;
    use url::Url;

    let source = DEMO.replace("('It''s OK,", "('😀, It''s OK ,");
    let workspace = Workspace::new();
    let uri = Url::parse("file:///test/Handlers.al").unwrap();
    workspace
        .documents
        .open(uri.clone(), source.clone())
        .unwrap();
    workspace
        .file_index
        .add_file(uri.to_file_path().unwrap(), source.clone());
    let before = &source[..source.find("It''s OK").unwrap()];
    let line = before.matches('\n').count() as u32;
    let column = before.rsplit('\n').next().unwrap().encode_utf16().count() as u32;
    let at = |offset: u32| Position {
        line,
        character: column + offset,
    };
    let range = Range {
        start: at(0),
        end: at(8),
    };
    assert_eq!(
        prepare_rename_checked(&workspace, &uri, at(3)).unwrap(),
        Some((range, "It's OK".to_string()))
    );
    assert_eq!(
        prepare_rename_checked(&workspace, &uri, range.end).unwrap(),
        None
    );
    let texts = renamed(&[&source], "It''s OK", "Fine");
    assert_eq!(
        texts[0],
        source
            .replace("It''s OK", "Fine")
            .replace("\"It's OK\"", "\"Fine\"")
    );
}

#[test]
fn a_handler_cannot_take_another_handlers_name_even_with_different_parameters() {
    for source in [DEMO.to_owned(), DEMO.replace(",My Confirm", "")] {
        let project = Project::new(&[&source, OTHER]);
        for start in ["mymessage", "MyMessage(Msg"] {
            assert!(
                matches!(
                    project.rename(start, "MY Confirm"),
                    Err(RenameError::Collision { .. })
                ),
                "{start}"
            );
        }
    }
}

#[test]
fn a_rename_cannot_capture_an_unresolved_list_entry_in_its_codeunit() {
    let source = DEMO.replace(",My Confirm", ",Missing");
    let project = Project::new(&[&source]);
    assert!(matches!(
        project.rename("mymessage", "Missing"),
        Err(RenameError::Collision { .. })
    ));
    let both = format!("{OTHER}{source}");
    let texts = renamed(&[&both], "MyMessage(Msg", "Missing");
    assert_eq!(
        texts[0],
        format!("{}{source}", OTHER.replace("MyMessage", "Missing"))
    );
}

#[test]
fn case_only_handler_rename_preserves_other_entries_and_scopes() {
    let texts = renamed(&[DEMO, OTHER], "mymessage,", "MYMESSAGE");
    let expected = DEMO
        .replace("('MyMessage')]", "('MYMESSAGE')]")
        .replace(",mymessage,", ",MYMESSAGE,")
        .replace("procedure MyMessage(", "procedure MYMESSAGE(");
    assert_eq!(texts, [expected, OTHER.to_string()]);
}

#[test]
fn a_test_or_plain_procedure_is_not_a_handler() {
    for source in [DEMO.to_owned(), DEMO.replacen("[Test]", "", 1)] {
        let source = source.replace("mymessage", "First");
        let project = Project::new(&[&source]);
        assert!(project.references("First,").is_empty());
        assert!(project.rename("First,", "Changed").unwrap().is_none());
        assert_eq!(project.references("First()"), ["First"]);
        let texts = renamed(&[&source], "First()", "Changed");
        assert_eq!(texts[0], source.replace("First()", "Changed()"));
    }
}
