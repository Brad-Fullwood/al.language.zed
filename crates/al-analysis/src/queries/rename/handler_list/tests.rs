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
