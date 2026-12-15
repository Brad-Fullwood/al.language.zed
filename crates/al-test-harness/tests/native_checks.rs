//! The programs the native build must refuse and the ones it must accept,
//! through both ways to it: `al-explorer pack-native` and the daemon's build
//! with the official compiler off.
//!
//! `alc_agrees_with_every_case` compares the same cases with Microsoft's
//! compiler and is ignored, because it needs `AL_TOOL_PATH` and `dotnet`:
//!
//! ```text
//! cargo test -p al-test-harness --test native_checks -- --ignored
//! ```

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use al_test_harness::al_explorer_binary;

/// One codeunit, built from the parts a case changes.
struct Case {
    name: &'static str,
    /// Local variables of `ProbeMethod`.
    locals: &'static str,
    /// Statements of `ProbeMethod`, which returns a Boolean.
    body: &'static str,
    /// Other members of the codeunit.
    members: &'static str,
    runtime: &'static str,
    /// The error Microsoft's compiler reports, `None` for a valid program.
    error: Option<&'static str>,
}

const A: &str = "A: Integer;";

const fn case(
    name: &'static str,
    locals: &'static str,
    body: &'static str,
    members: &'static str,
    error: Option<&'static str>,
) -> Case {
    Case {
        name,
        locals,
        body,
        members,
        runtime: "15.0",
        error,
    }
}

const CASES: &[Case] = &[
    case("the base program", A, "A := 1; exit(A = 1);", "", None),
    case("text to Integer", A, "A := 'nonsense'; exit(A = 1);", "", Some("AL0122")),
    case("break outside a loop", A, "break; A := 1; exit(A = 1);", "", Some("AL0137")),
    case("exit with a text", A, "A := 1; exit('word');", "", Some("AL0122")),
    case(
        "argument of another type",
        A,
        "Consume('not an integer'); exit(A = 1);",
        "local procedure Consume(I: Integer) begin end;",
        Some("AL0133"),
    ),
    case(
        "missing argument",
        A,
        "Consume(); exit(A = 1);",
        "local procedure Consume(I: Integer) begin end;",
        Some("AL0135"),
    ),
    case(
        "two locals of one name",
        "A: Integer; a: Text;",
        "A := 1; exit(A = 1);",
        "",
        Some("AL0121"),
    ),
    case(
        "unknown table",
        "A: Integer; C: Record \"QQQ Unknown\";",
        "A := 1; exit(A = 1);",
        "",
        Some("AL0185"),
    ),
    Case {
        name: "continue on runtime 14",
        locals: A,
        body: "continue; A := 1; exit(A = 1);",
        members: "",
        runtime: "14.0",
        error: Some("AL0118"),
    },
    case("text condition", A, "if 'oops' then A := 1; exit(A = 1);", "", Some("AL0122")),
    case("unknown type", "A: BogusType;", "A := 1; exit(A = 1);", "", Some("AL0134")),
    case(
        "constant for a var parameter",
        A,
        "Consume(1); exit(A = 1);",
        "local procedure Consume(var I: Integer) begin end;",
        Some("AL0130"),
    ),
    case(
        "overloads told apart by type",
        A,
        "A := Sum(1); A += Sum('two'); exit(A = 1);",
        "local procedure Sum(I: Integer): Integer begin exit(I); end; \
         local procedure Sum(T: Text): Integer begin exit(StrLen(T)); end;",
        None,
    ),
    case("end in a string", A, "A := StrLen('end;'); exit(A = 1);", "", None),
    // Neighbours of the rows above.
    case(
        "too many arguments",
        A,
        "Consume(1, 2); exit(A = 1);",
        "local procedure Consume(I: Integer) begin end;",
        Some("AL0126"),
    ),
    case(
        "value returned by a procedure without a return type",
        A,
        "Quiet(); exit(A = 1);",
        "local procedure Quiet() begin exit(1); end;",
        Some("AL0139"),
    ),
    case(
        "result of a procedure that has none",
        A,
        "A := Quiet(); exit(A = 1);",
        "local procedure Quiet() begin end;",
        Some("AL0122"),
    ),
    case("continue outside a loop", A, "continue; exit(A = 1);", "", Some("AL0873")),
    case(
        "two globals of one name",
        A,
        "exit(A = 1);",
        "var G: Integer; g: Text;",
        Some("AL0155"),
    ),
    case(
        "a local named like a parameter",
        A,
        "exit(A = 1);",
        "local procedure Both(P: Integer) var p: Text; begin end;",
        Some("AL0121"),
    ),
    case("not of a text variable", "T: Text; A: Integer;", "if T then; exit(A = 1);", "", Some("AL0122")),
    case(
        "names and words in text and comments",
        A,
        "A := 1; // break; exit('word');\n        /* continue; */ Message('break; continue; exit(1)'); exit(A = 1);",
        "",
        None,
    ),
    case(
        "break and continue inside loops",
        A,
        "for A := 1 to 3 do if A = 2 then continue else break; repeat case A of 1: break; end; until true; exit(A = 1);",
        "",
        None,
    ),
    case(
        "a local hides a global of another type",
        "A: Integer; G: Text;",
        "G := 'text'; A := StrLen(G); exit(A = 1);",
        "var G: Integer;",
        None,
    ),
    case(
        "conversions the compiler makes",
        "A: Integer; D: Decimal; C: Code[20]; T: Text[50]; G: Guid; B: Boolean; V: Variant; Ch: Char;",
        "A := 'x'; D := A; A := D; A := 7 / 2; C := 'a'; T := C + 'b' + T; G := T; V := A; B := V; Ch := T[1]; A := Ch; D := -A * 2; B := not (A > 1) and (T <> C); exit(B);",
        "",
        None,
    ),
    case(
        "a try function has a Boolean result",
        A,
        "if not Attempt() then A := 2; exit(Attempt());",
        "[TryFunction] local procedure Attempt() begin Error('no'); end;",
        None,
    ),
    case(
        "a named return value",
        A,
        "exit(Named() = 1);",
        "local procedure Named() Result: Integer begin Result := 1; end;",
        None,
    ),
    case(
        "a procedure named like a system function",
        A,
        "A := StrLen(1, 2); exit(A = 1);",
        "local procedure StrLen(I: Integer; J: Integer): Integer begin exit(I + J); end;",
        None,
    ),
    case(
        "an assignable var argument",
        "A: Integer; L: array[3] of Integer;",
        "Consume(A); Consume(L[1]); Consume(G); exit(A = 1);",
        "var G: Integer; local procedure Consume(var I: Integer) begin end;",
        None,
    ),
];

fn source(case: &Case) -> String {
    // A `var` section comes before the procedures of an object.
    let (globals, procedures) = match case.members.strip_prefix("var ") {
        Some(rest) => match rest.find("local procedure") {
            Some(at) => (&rest[..at], &rest[at..]),
            None => (rest, ""),
        },
        None => ("", case.members),
    };
    let globals = if globals.is_empty() {
        String::new()
    } else {
        format!("    var\n        {globals}\n\n")
    };
    format!(
        "codeunit 50100 Probe\n{{\n{globals}    procedure ProbeMethod(): Boolean\n    var\n        {}\n    begin\n        {}\n    end;\n\n    {procedures}\n}}\n",
        case.locals, case.body
    )
}

fn write_case(project: &Path, case: &Case) {
    write_project(project, case.runtime, "", &source(case));
}

/// A project of one source file. `manifest` adds members to `app.json`.
fn write_project(project: &Path, runtime: &str, manifest: &str, source: &str) {
    for folder in [".zed", "src"] {
        std::fs::create_dir_all(project.join(folder)).unwrap();
    }
    std::fs::write(
        project.join(".zed/settings.json"),
        r#"{"al.useOfficialCompiler":false}"#,
    )
    .unwrap();
    std::fs::write(
        project.join("app.json"),
        format!(
            r#"{{"id":"d7a8e5f1-1234-5678-9abc-def012345678","name":"Probe","publisher":"P","version":"1.0.0.0","runtime":"{runtime}","target":"OnPrem",{manifest}"idRanges":[{{"from":50100,"to":50199}}],"dependencies":[]}}"#
        ),
    )
    .unwrap();
    std::fs::write(project.join("src/Probe.Codeunit.al"), source).unwrap();
}

fn explorer(project: &Path, arguments: &[&str]) -> Output {
    Command::new(al_explorer_binary())
        .current_dir(project)
        .args(arguments)
        .output()
        .expect("run al-explorer")
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The diagnostic codes a build printed.
fn codes(printed: &str) -> Vec<String> {
    let mut codes: Vec<String> = printed
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| {
            word.strip_prefix("ALN")
                .or_else(|| word.strip_prefix("AL"))
                .is_some_and(|digits| {
                    digits.len() == 4 && digits.bytes().all(|b| b.is_ascii_digit())
                })
        })
        .map(str::to_string)
        .collect();
    codes.sort();
    codes.dedup();
    codes
}

/// Every case against one path, as the mismatches found.
fn mismatches(path: &str, case: &Case, output: &Output, app: &Path) -> Vec<String> {
    let printed = text(output);
    let wanted: Vec<String> = case.error.iter().map(|code| code.to_string()).collect();
    let accepted = output.status.success() && app.is_file();
    let found = codes(&printed);
    if accepted == case.error.is_none() && found == wanted {
        return Vec::new();
    }
    vec![format!(
        "{path}, {}: wanted {wanted:?}, got {found:?}, accepted: {accepted}\n{printed}",
        case.name
    )]
}

#[test]
fn pack_native_decides_every_case_as_alc_does() {
    let mut wrong = Vec::new();
    for case in CASES {
        let project = tempfile::tempdir().unwrap();
        write_case(project.path(), case);
        let app = project.path().join("probe.app");
        let output = explorer(
            project.path(),
            &["pack-native", "--project", ".", "--out", "probe.app"],
        );
        wrong.extend(mismatches("pack-native", case, &output, &app));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn the_daemon_native_build_decides_every_case_as_alc_does() {
    let project = tempfile::tempdir().unwrap();
    let app = project.path().join("P_Probe_1.0.0.0.app");
    let mut wrong = Vec::new();
    for case in CASES {
        write_case(project.path(), case);
        let _ = std::fs::remove_file(&app);
        let output = explorer(project.path(), &["compile"]);
        wrong.extend(mismatches("daemon", case, &output, &app));
    }
    let _ = explorer(project.path(), &["daemon-shutdown"]);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A table the project does not declare could be in the base application,
/// which the manifest asks for and the project does not have. Both paths
/// report that and write the package.
#[test]
fn an_unknown_table_with_a_package_missing_is_reported_and_built() {
    let source = "codeunit 50100 Probe\n{\n    procedure ProbeMethod()\n    var\n        C: Record \"QQQ Unknown\";\n    begin\n    end;\n}\n";
    let project = tempfile::tempdir().unwrap();
    write_project(
        project.path(),
        "15.0",
        r#""platform":"29.0.0.0","application":"29.0.0.0","#,
        source,
    );
    let mut wrong = Vec::new();
    for (path, arguments, app) in [
        (
            "pack-native",
            &["pack-native", "--project", ".", "--out", "probe.app"][..],
            "probe.app",
        ),
        ("daemon", &["compile"][..], "P_Probe_1.0.0.0.app"),
    ] {
        let output = explorer(project.path(), arguments);
        let printed = text(&output);
        let built = output.status.success() && project.path().join(app).is_file();
        if !built || codes(&printed) != ["ALN2005"] || !printed.contains("Base Application") {
            wrong.push(format!("{path}: built {built}\n{printed}"));
        }
    }
    let _ = explorer(project.path(), &["daemon-shutdown"]);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn alc() -> PathBuf {
    let alc =
        PathBuf::from(std::env::var_os("AL_TOOL_PATH").expect("AL_TOOL_PATH")).join("alc.dll");
    assert!(alc.is_file(), "{} is missing", alc.display());
    alc
}

/// Compile `project` with Microsoft's compiler and an empty package folder.
fn run_alc(project: &Path, app: &Path) -> String {
    let packages = project.join(".alpackages");
    std::fs::create_dir_all(&packages).unwrap();
    let output = Command::new("dotnet")
        .arg(alc())
        .arg(format!("/project:{}", project.display()))
        .arg(format!("/packagecachepath:{}", packages.display()))
        .arg(format!("/out:{}", app.display()))
        .output()
        .expect("run alc");
    text(&output)
}

/// Types the conversion matrix declares variables of, as `(name, type)`.
const MATRIX_TYPES: &[(&str, &str)] = &[
    ("Bo", "Boolean"),
    ("Nt", "Integer"),
    ("Bi", "BigInteger"),
    ("De", "Decimal"),
    ("By", "Byte"),
    ("Ch", "Char"),
    ("Du", "Duration"),
    ("Op", "Option A,B"),
    ("En", "Enum \"Probe Enum\""),
    ("Te", "Text"),
    ("T1", "Text[10]"),
    ("Co", "Code[10]"),
    ("Gu", "Guid"),
    ("Da", "Date"),
    ("Ti", "Time"),
    ("Dt", "DateTime"),
    ("Df", "DateFormula"),
    ("Va", "Variant"),
    ("Jo", "JsonObject"),
    ("Li", "List of [Integer]"),
    ("Re", "Record \"Probe Table\""),
    ("Cu", "Codeunit Probe"),
];

/// Values the matrix converts besides the variables.
const MATRIX_VALUES: &[&str] = &[
    "'x'",
    "'text'",
    "1",
    "1.5",
    "true",
    "20260101D",
    "120000T",
    "La",
    "Nt + 1",
    "Nt / 2",
    "Te + 'x'",
    "Nt = 1",
    "StrLen(Te)",
    "Today()",
    "Ret()",
    "(Nt)",
    "-Nt",
];

/// Every assignment, `exit`, condition and argument of one type to another,
/// on a line of its own, and the `(line, code)` pairs each compiler reports.
fn conversion_matrix() -> String {
    let mut sources: Vec<String> = MATRIX_TYPES
        .iter()
        .map(|(name, _)| name.to_string())
        .collect();
    sources.extend(MATRIX_VALUES.iter().map(|value| value.to_string()));
    let mut members = String::new();
    let mut body = String::new();
    for (target, ty) in MATRIX_TYPES {
        members.push_str(&format!(
            "    local procedure Take{target}(P: {ty}) begin end;\n    local procedure Ref{target}(var P: {ty}) begin end;\n    local procedure Exit{target}(): {ty} var X: {ty}; begin\n"
        ));
        for source in &sources {
            members.push_str(&format!("        exit({source});\n"));
        }
        members.push_str("        exit(X);\n    end;\n");
        for source in &sources {
            body.push_str(&format!("        {target} := {source};\n"));
            body.push_str(&format!("        Take{target}({source});\n"));
            body.push_str(&format!("        Ref{target}({source});\n"));
        }
    }
    for source in &sources {
        body.push_str(&format!("        if {source} then;\n"));
    }
    let locals: String = MATRIX_TYPES
        .iter()
        .map(|(name, ty)| format!("        {name}: {ty};\n"))
        .collect();
    format!(
        "enum 50100 \"Probe Enum\" {{ value(0; A) {{ }} value(1; B) {{ }} }}\n\
         table 50100 \"Probe Table\" {{ fields {{ field(1; F; Integer) {{ }} }} }}\n\
         codeunit 50100 Probe\n{{\n    var\n{locals}        La: Label 'x';\n\n    procedure ProbeMethod()\n    begin\n{body}    end;\n\n    local procedure Ret() begin end;\n\n{members}}}\n"
    )
}

/// `(line, code)` of each error a compiler printed for `Probe.Codeunit.al`.
fn located_errors(printed: &str, codes: &[&str]) -> std::collections::BTreeSet<(u32, String)> {
    printed
        .lines()
        .filter_map(|line| {
            let code = codes
                .iter()
                .find(|code| line.contains(&format!(" {code}:")))?;
            let at = line.find("Probe.Codeunit.al")? + "Probe.Codeunit.al".len();
            let digits: String = line[at + 1..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            Some((digits.parse().ok()?, code.to_string()))
        })
        .collect()
}

/// Each conversion the native checks refuse, Microsoft's compiler refuses with
/// the same code on the same line. The ones only `alc` refuses are printed.
#[test]
#[ignore = "needs Microsoft's compiler: set AL_TOOL_PATH"]
fn alc_refuses_every_conversion_the_native_checks_refuse() {
    let project = tempfile::tempdir().unwrap();
    write_project(project.path(), "15.0", "", &conversion_matrix());
    let checked = ["AL0122", "AL0130", "AL0133", "AL0173"];
    let native_output = explorer(
        project.path(),
        &["pack-native", "--project", ".", "--out", "native.app"],
    );
    let native = located_errors(&text(&native_output), &checked);
    let alc_output = run_alc(project.path(), &project.path().join("alc.app"));
    let microsoft = located_errors(&alc_output, &checked);
    assert!(!microsoft.is_empty(), "{alc_output}");
    let matrix = conversion_matrix();
    let lines: Vec<&str> = matrix.lines().collect();
    let show = |(line, code): &(u32, String)| {
        format!(
            "{line} {code}: {}",
            lines.get(*line as usize - 1).map_or("", |text| text.trim())
        )
    };
    let missed: Vec<String> = microsoft.difference(&native).map(show).collect();
    println!(
        "alc refuses {}, the native checks {}, {} only alc:\n{}",
        microsoft.len(),
        native.len(),
        missed.len(),
        missed.join("\n")
    );
    let false_errors: Vec<String> = native.difference(&microsoft).map(show).collect();
    assert!(native.len() > 100, "{}", text(&native_output));
    assert!(false_errors.is_empty(), "{}", false_errors.join("\n"));
}

#[test]
#[ignore = "needs Microsoft's compiler: set AL_TOOL_PATH"]
fn alc_agrees_with_every_case() {
    let mut wrong = Vec::new();
    for case in CASES {
        let project = tempfile::tempdir().unwrap();
        write_case(project.path(), case);
        let app = project.path().join("probe.app");
        let printed = run_alc(project.path(), &app);
        let errors: Vec<String> = codes(
            &printed
                .lines()
                .filter(|line| line.contains(": error "))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let wanted: Vec<String> = case.error.iter().map(|code| code.to_string()).collect();
        if errors != wanted || app.is_file() != case.error.is_none() {
            wrong.push(format!("{}: wanted {wanted:?}\n{printed}", case.name));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
