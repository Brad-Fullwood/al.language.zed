//! Refreshing a translator's file: what stays, what is refused, what changes.

use super::*;

const NAMESPACE: &str = "urn:oasis:names:tc:xliff:document:1.2";

/// A generated file with `units` as the content of its group.
fn generated(units: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<xliff version=\"1.2\" xmlns=\"{NAMESPACE}\">\n  <file datatype=\"xml\" source-language=\"en-US\" target-language=\"en-US\" original=\"Test App\">\n    <body>\n      <group id=\"body\">\n{units}      </group>\n    </body>\n  </file>\n</xliff>\n"
    )
}

/// A French language file laid out as `generated` is.
fn language(units: &str) -> String {
    generated(units).replace("target-language=\"en-US\"", "target-language=\"fr-FR\"")
}

fn unit(id: &str, source: &str, target: &str, notes: &str) -> String {
    let target = if target.is_empty() {
        String::new()
    } else {
        format!("          {target}\n")
    };
    format!(
        "        <trans-unit id=\"{id}\" translate=\"yes\" xml:space=\"preserve\">\n          <source>{source}</source>\n{target}{notes}        </trans-unit>\n"
    )
}

fn rejected(generated: &str, language: &str) -> RefreshError {
    check_refresh_inputs(generated, language).expect_err("is refused")
}

#[test]
fn an_empty_project_and_an_empty_source_are_accepted() {
    check_refresh_inputs(&generated(""), &language("")).expect("no units");
    let empty = unit("T1", "", "", "");
    let closed = empty.replace("<source></source>", "<source/>");
    check_refresh_inputs(&generated(&empty), &language(&closed)).expect("an empty source");
}

/// Each input has one fault, and each is refused in either file.
#[test]
fn inputs_with_ambiguous_units_are_refused() {
    let one = unit("T1", "Hello", "", "");
    let good = language(&one);
    for (file, code) in [
        (language(&one.repeat(2)), "duplicate-unit-id"),
        ("<unrelated/>".to_string(), "not-xliff"),
        (
            good.replace(NAMESPACE, "urn:example:other"),
            "unsupported-version",
        ),
        (
            good.replace("version=\"1.2\"", "version=\"2.0\""),
            "unsupported-version",
        ),
        (
            good.replace("xliff version=\"1.2\"", "xliff"),
            "unsupported-version",
        ),
        (
            format!("<xliff version=\"1.2\" xmlns=\"{NAMESPACE}\"/>"),
            "missing-file",
        ),
        (
            format!("<xliff version=\"1.2\" xmlns=\"{NAMESPACE}\"><file/></xliff>"),
            "missing-body",
        ),
        (good.replace("</file>", "</file><file/>"), "multiple-files"),
        (good.replace("</body>", "</body><body/>"), "multiple-bodies"),
        (
            good.replace("          <source>Hello</source>\n", ""),
            "missing-source",
        ),
        (
            good.replace("</source>", "</source><source>Hi</source>"),
            "duplicate-source",
        ),
        (
            good.replace("</source>", "</source><target/><target/>"),
            "duplicate-target",
        ),
        (good.replace(" id=\"T1\"", ""), "missing-unit-id"),
        (good.replace(" id=\"T1\"", " id=\" \""), "missing-unit-id"),
        (
            good.replace("<body>", "<header><trans-unit id=\"T2\"/></header><body>"),
            "misplaced-unit",
        ),
        (good.replace("</source>", "</target>"), "malformed-xml"),
        (good.replace("</xliff>", ""), "malformed-xml"),
        (
            good.replace("</xliff>", "</xliff><xliff version=\"1.2\"/>"),
            "malformed-xml",
        ),
        (good.replace("Hello", "&undeclared;"), "malformed-xml"),
        (good.replace("<source", "<p:source"), "malformed-xml"),
        (format!("\u{feff}\u{feff}{good}"), "malformed-xml"),
        (String::new(), "not-xliff"),
        (good.replace("utf-8", "iso-8859-1"), "unsupported-encoding"),
    ] {
        match rejected(&good, &file) {
            RefreshError::Language(rejection) => assert_eq!(rejection.code, code, "{file}"),
            other => panic!("{code}: {other:?}"),
        }
        match rejected(&file, &good) {
            RefreshError::Generated(rejection) => assert_eq!(rejection.code, code, "{file}"),
            other => panic!("{code}: {other:?}"),
        }
    }
}

#[test]
fn a_refusal_names_the_unit_and_its_lines() {
    let one = unit("T1", "Hello", "", "");
    let error = rejected(&generated(&one), &language(&one.repeat(2)));
    assert_eq!(
        error,
        RefreshError::Language(XliffRejection::new(
            "duplicate-unit-id",
            "trans-unit id 'T1' is on line 6 and on line 9"
        ))
    );
}
