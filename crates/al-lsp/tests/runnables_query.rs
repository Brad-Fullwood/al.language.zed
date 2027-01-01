//! Runs `languages/al/runnables.scm` against AL source and checks what Zed gets
//! from each match: the `al-test` tag, the `@run` position and the `@codeunit`
//! and `@method` captures that the "AL: Run Test" task reads as
//! `$ZED_CUSTOM_codeunit` and `$ZED_CUSTOM_method`.

use std::collections::BTreeSet;
use std::path::PathBuf;
use tree_sitter::{Parser, Query, QueryCursor, StreamingIterator};

const FIXTURE: &str = r#"codeunit 50100 "First Tests"
{
    Subtype = Test;

    [Test]
    procedure PlainName()
    begin
    end;

    procedure Helper()
    begin
    end;
}

table 50100 "Not A Codeunit"
{
    [Test]
    procedure InATable()
    begin
    end;
}

codeunit 50101 "Second Tests"
{
    Subtype = Test;

    [test]
    procedure LowerCase()
    begin
    end;

    [TEST]
    procedure "Quoted Name"()
    begin
    end;

    [handlerfunctions('ConfirmHandler')]
    procedure WithHandler()
    begin
    end;
}

codeunit 50102 "Attribute Shapes"
{
    Subtype = Test;
    TestPermissions = Disabled;

    [Test]
    [TestPermissions(TestPermissions::Restrictive)]
    procedure TestThenPermissions()
    begin
    end;

    [TestPermissions(TestPermissions::Restrictive)]
    [Test]
    procedure PermissionsThenTest()
    begin
    end;

    [TestPermissions(TestPermissions::Restrictive)]
    procedure PermissionsAlone()
    begin
    end;

    [Test]
    [HandlerFunctions('ConfirmHandler')]
    procedure TestThenHandler()
    begin
    end;

    [HandlerFunctions('ConfirmHandler')]
    [Test]
    procedure HandlerThenTest()
    begin
    end;
}

codeunit 50103 "Names"
{
    Subtype = Test;

    [Test]
    procedure "Pay `touch x`"()
    begin
    end;

    [Test]
    procedure "Cost $HOME"()
    begin
    end;

    [Test]
    procedure "O'Brien, ""yes"" $(echo x)!"()
    begin
    end;

    [Test]
    procedure "One; Two"()
    begin
    end;

    [Test]
    procedure "Zahlung Prüfen 2.0-a_b"()
    begin
    end;

    [Test]
    procedure "ราคาที่ดี"()
    begin
    end;

    [Test]
    procedure "-x"()
    begin
    end;

    [Test]
    procedure "--x"()
    begin
    end;

    [Test]
    procedure "x-y"()
    begin
    end;
}
"#;

fn runnables_source() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../languages/al/runnables.scm");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Every match as (codeunit id, method text, run text, tag).
fn runnables(source: &str) -> Vec<(String, String, String, String)> {
    let language = al_syntax::parser::language();
    let query = Query::new(&language, &runnables_source()).expect("runnables.scm compiles");
    let mut parser = Parser::new();
    parser.set_language(&language).expect("AL grammar loads");
    let tree = parser.parse(source, None).expect("fixture parses");

    let capture = |name: &str| {
        query
            .capture_index_for_name(name)
            .unwrap_or_else(|| panic!("runnables.scm has no @{name} capture"))
    };
    let (codeunit, method, run) = (capture("codeunit"), capture("method"), capture("run"));

    let mut found = Vec::new();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(&query, tree.root_node(), source.as_bytes());
    while let Some(m) = matches.next() {
        let text = |index: u32| {
            m.captures
                .iter()
                .find(|c| c.index == index)
                .map(|c| c.node.utf8_text(source.as_bytes()).unwrap().to_string())
                .unwrap_or_default()
        };
        let tag = query
            .property_settings(m.pattern_index)
            .iter()
            .find(|p| &*p.key == "tag")
            .and_then(|p| p.value.as_deref())
            .unwrap_or_default()
            .to_string();
        found.push((text(codeunit), text(method), text(run), tag));
    }
    found
}

#[test]
fn each_test_procedure_gets_one_runnable_with_its_codeunit_and_method() {
    let found = runnables(FIXTURE);
    for (codeunit, method, run, tag) in &found {
        assert_eq!(tag, "al-test", "{codeunit} {method}");
        assert_eq!(run, method, "the button sits on the method name");
    }
    let pairs: BTreeSet<(String, String)> = found
        .iter()
        .map(|(codeunit, method, _, _)| (codeunit.clone(), method.clone()))
        .collect();
    let expected: BTreeSet<(String, String)> = [
        ("50100", "PlainName"),
        ("50101", "LowerCase"),
        ("50101", "\"Quoted Name\""),
        ("50102", "TestThenPermissions"),
        ("50102", "PermissionsThenTest"),
        ("50102", "TestThenHandler"),
        ("50102", "HandlerThenTest"),
        ("50103", "\"Zahlung Prüfen 2.0-a_b\""),
        // Thai vowel and tone signs are combining marks, not letters.
        ("50103", "\"ราคาที่ดี\""),
        ("50103", r#""Pay `touch x`""#),
        ("50103", r#""Cost $HOME""#),
        ("50103", r#""One; Two""#),
        ("50103", r#""O'Brien, ""yes"" $(echo x)!""#),
        ("50103", r#""-x""#),
        ("50103", r#""--x""#),
        ("50103", "\"x-y\""),
    ]
    .into_iter()
    .map(|(c, m)| (c.to_string(), m.to_string()))
    .collect();
    assert_eq!(pairs, expected, "matches: {found:?}");
    assert_eq!(
        found.len(),
        expected.len(),
        "one match per procedure: {found:?}"
    );
}
