use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const DEMO: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/Dispatch.al");

fn reported_file(site: &Value) -> PathBuf {
    Path::new(site["file"].as_str().unwrap())
        .canonicalize()
        .unwrap()
}

fn run(args: &[&str]) -> Output {
    let scratch = tempfile::tempdir().unwrap();
    Command::new(env!("CARGO_BIN_EXE_al-explorer"))
        .current_dir(scratch.path())
        .args(["field-journey", DEMO])
        .args(args)
        .output()
        .unwrap()
}

const FORMATS: &[&[&str]] = &[
    &[],
    &["--json"],
    &["--compact"],
    &["--markdown"],
    &["--svg"],
    &["--html"],
];

#[test]
fn dispatch_uses_match_the_declaration() {
    for format in FORMATS {
        let declaration = run(&[&["8", "20"][..], format].concat());
        assert!(declaration.status.success(), "{declaration:?}");
        for (line, col) in [("17", "21"), ("29", "31"), ("60", "37")] {
            let output = run(&[&[line, col][..], format].concat());
            assert!(output.status.success(), "{line}:{col} {output:?}");
            assert_eq!(output.stdout, declaration.stdout, "{line}:{col} {format:?}");
        }
    }
}

fn journey_in(root: &Path, args: &[&str], format: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_al-explorer"))
        .current_dir(root)
        .arg("field-journey")
        .args(args)
        .args(format)
        .output()
        .unwrap()
}

#[test]
fn cross_file_use_keeps_declaration_spelling_and_export_directory() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("Tables")).unwrap();
    let table = "Tables/Dispatch.al";
    let usage = "Writer.al";
    std::fs::write(
        dir.path().join(table),
        "namespace Shipping;\ntable 50300 Dispatch { fields { field(1; Qty; Integer) {} } }",
    )
    .unwrap();
    let prefix = "        /* 🚚 */ D.";
    let source = format!(
        "codeunit 50301 Writer {{
    procedure Book(D: Record Shipping.Dispatch; Other: Record Missing.Dispatch)
    begin
{prefix}qty := 1;
        Other.Qty := 2;
    end;
}}"
    );
    std::fs::write(dir.path().join(usage), source).unwrap();
    let column = (prefix.encode_utf16().count() + 1).to_string();
    let query = |args: &[&str], format: &[&str]| journey_in(dir.path(), args, format);
    let missing = query(&[usage, "4", &column], &["--json"]);
    assert!(!missing.status.success(), "{missing:?}");
    for format in FORMATS {
        let declaration = query(&[table, "2", "42", usage], format);
        assert!(declaration.status.success(), "{declaration:?}");
        let selected = query(&[usage, "4", &column, table], format);
        assert!(selected.status.success(), "{selected:?}");
        assert_eq!(selected.stdout, declaration.stdout, "{format:?}");
        let discovered = query(&[usage, "4", &column, "--source-dir", "Tables"], format);
        assert!(discovered.status.success(), "{discovered:?}");
        assert_eq!(discovered.stdout, declaration.stdout, "{format:?}");
        if *format == ["--json"] {
            let json: Value = serde_json::from_slice(&selected.stdout).unwrap();
            assert_eq!(json["field"], "Qty");
            let sites = json["sites"].as_array().unwrap();
            assert_eq!(sites.len(), 2, "{json}");
            assert_eq!(sites[0]["kind"], "declaration");
            assert_eq!(
                reported_file(&sites[0]),
                dir.path().join(table).canonicalize().unwrap()
            );
            assert_eq!(sites[1]["kind"], "assignment");
            assert_eq!(
                reported_file(&sites[1]),
                dir.path().join(usage).canonicalize().unwrap()
            );
            assert_eq!(sites[1]["line"], 4);
            assert_eq!(sites[1]["column"], prefix.encode_utf16().count() + 1);
        }
    }
    let output = query(&[usage, "5", "16", table], &["--json"]);
    assert!(!output.status.success(), "{output:?}");

    // Graph identity still uses short table names. A qualified receiver
    // alone cannot disambiguate every other site in the export.
    std::fs::write(
        dir.path().join("Billing.al"),
        "namespace Billing;\ntable 50302 Dispatch { fields { field(1; Qty; Integer) {} } }",
    )
    .unwrap();
    for args in [
        [usage, "4", &column, table, "Billing.al"],
        [table, "2", "42", usage, "Billing.al"],
    ] {
        let output = query(&args, &["--json"]);
        assert!(!output.status.success(), "{output:?}");
        assert!(serde_json::from_slice::<Value>(&output.stdout).unwrap()["error"].is_string());
    }
}

#[test]
fn bound_dispatch_sites_only() {
    let output = run(&["8", "18", "--compact"]);
    assert!(output.status.success(), "{output:?}");
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let sites = json["sites"].as_array().unwrap();
    assert_eq!(
        sites
            .iter()
            .map(|s| (
                s["line"].as_u64().unwrap(),
                s["column"].as_u64().unwrap(),
                s["kind"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        [
            (8, 18, "declaration"),
            (17, 18, "assignment"),
            (29, 27, "validate"),
            (60, 34, "read"),
            (87, 40, "read"),
            (102, 27, "unknown")
        ],
        "{json}"
    );
    assert_eq!(json["dynamic_lookups"].as_array().unwrap().len(), 1);
    assert_eq!(json["dynamic_lookups"][0]["line"], 39);
    assert_eq!(sites[2]["subscriber"], true);
    assert_eq!(sites[2]["procedure"], "ApplyOverride");
    assert_eq!(sites[3]["object"], "page Demo Dispatch Card");
    assert_eq!(sites[4]["object"], "report Demo Dispatch List");
    assert_eq!(String::from_utf8(output.stdout).unwrap().lines().count(), 1);
    let text = run(&["8", "21"]);
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(
        text.contains("ApplyOverride [subscriber]") && text.contains("Dispatch.al:29:27"),
        "{text}"
    );
}

#[test]
fn equivalent_paths_share_one_declaration_but_a_second_file_is_ambiguous() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("Dispatch #1.al");
    let other = root.path().join("Other.al");
    std::fs::copy(DEMO, &file).unwrap();
    std::fs::copy(DEMO, &other).unwrap();
    std::fs::create_dir(root.path().join("sub")).unwrap();
    // On Windows canonicalize supplies a verbatim path alongside the relative one.
    let mut command = Command::new(env!("CARGO_BIN_EXE_al-explorer"));
    command
        .current_dir(root.path())
        .args([
            "field-journey",
            "sub/../Dispatch #1.al",
            "8",
            "18",
            "--json",
        ])
        .arg(file.canonicalize().unwrap());
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let sites = json["sites"].as_array().unwrap();
    let lookups = json["dynamic_lookups"].as_array().unwrap();
    assert_eq!(sites.len(), 6);
    assert_eq!(lookups.len(), 1);
    let expected = file.canonicalize().unwrap();
    for location in sites.iter().chain(lookups) {
        assert_eq!(reported_file(location), expected, "{location}");
    }

    let output = command.arg(other).output().unwrap();
    assert!(!output.status.success());
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["error"], "Ambiguous or missing table Demo Dispatch");
}

#[test]
fn refuse_unresolved_or_ambiguous_selections() {
    let scratch = tempfile::tempdir().unwrap();
    let other = scratch.path().join("Duplicate.al");
    std::fs::write(
        &other,
        r#"table 50200 "Demo Dispatch" { fields { field(1; X; Integer) { } } }"#,
    )
    .unwrap();
    for args in [
        &["17", "21", other.to_str().unwrap(), "--json"][..],
        &["17", "12", "--json"],  // receiver
        &["17", "30", "--json"],  // past the closing quote
        &["100", "25", "--json"], // comment
        &["101", "31", "--json"], // string
        &["0", "18", "--json"],
        &["8", "18", other.to_str().unwrap(), "--json"],
        &["8", "18", "--ask-tenant", "--json"],
    ] {
        let output = run(args);
        assert!(!output.status.success(), "{args:?}");
        assert!(serde_json::from_slice::<Value>(&output.stdout).unwrap()["error"].is_string());
    }
}

#[test]
fn explicit_source_set_with_utf16_and_an_unresolved_receiver() {
    let scratch = tempfile::tempdir().unwrap();
    let extra = scratch.path().join("Extra.al");
    let source = r#"codeunit 50201 Extra
{
    procedure CopyValue(D: Record "Demo Dispatch"; Other: Record Missing)
    var
        Route: Code[10];
    begin
        /* 🚚 */ Route := D."Route Code";
        Other."Route Code" := 'NO';
    end;
}"#;
    std::fs::write(&extra, source).unwrap();
    let path = extra.to_str().unwrap();
    let output = run(&["8", "18", path, path, "--json"]);
    assert!(output.status.success(), "{output:?}");
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let sites = json["sites"].as_array().unwrap();
    let expected = extra.canonicalize().unwrap();
    let extra_sites = sites
        .iter()
        .filter(|s| reported_file(s) == expected)
        .collect::<Vec<_>>();
    assert_eq!(extra_sites.len(), 1, "{json}");
    assert_eq!(extra_sites[0]["kind"], "read");
    assert_eq!(extra_sites[0]["line"], 7);
    assert_eq!(
        extra_sites[0]["column"],
        "        /* 🚚 */ Route := D.".encode_utf16().count() + 1
    );
}

#[test]
fn validate_value_is_a_read_even_when_the_destination_has_the_same_name() {
    let scratch = tempfile::tempdir().unwrap();
    let extra = scratch.path().join("Copy.al");
    std::fs::write(
        &extra,
        r#"codeunit 50211 Extra {
    procedure CopyValue(D: Record "Demo Dispatch"; O: Record "Other Dispatch")
    begin
        O.Validate("Route Code", D."Route Code");
        D.Validate("Route Code", D."Route Code");
        D.SetRange("Route Code", 'ROAD');
    end;
}"#,
    )
    .unwrap();
    let path = extra.to_str().unwrap();
    let output = run(&["8", "18", path, "--json"]);
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let expected = extra.canonicalize().unwrap();
    let uses = json["sites"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| reported_file(s) == expected)
        .map(|s| s["kind"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(uses, ["read", "validate", "read", "unknown"]);
}

fn probe(body: &str, name: &str) -> Vec<String> {
    let root = tempfile::tempdir().unwrap();
    let table = root.path().join("Table.al");
    let usage = root.path().join("Usage.al");
    let src = format!(
        "namespace Shipping;\ntable 50300 Dispatch {{ fields {{ field(1; {name}; Integer) {{ }} }} {} }}",
        body.strip_prefix("inside:").unwrap_or("")
    );
    std::fs::write(&table, src.replace("Status; Integer", "Status; Option")).unwrap();
    std::fs::write(
        &usage,
        if body.starts_with("inside:") {
            ""
        } else {
            body
        },
    )
    .unwrap();
    let col = src.lines().nth(1).unwrap().find(name).unwrap() + 1;
    let out = Command::new(env!("CARGO_BIN_EXE_al-explorer"))
        .arg("field-journey")
        .arg(table)
        .arg("2")
        .arg(col.to_string())
        .arg(usage)
        .arg("--json")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    json["sites"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["kind"].as_str().unwrap().to_owned())
        .filter(|k| k != "declaration")
        .collect()
}

#[test]
fn overloaded_record_calls_follow_the_argument_type() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("Overloads.al");
    let integer = "procedure Pick(I: Integer): Record Dispatch begin end;";
    let text = "procedure Pick(T: Text): Record Other begin end;";
    for (first, second) in [(integer, text), (text, integer)] {
        let source = format!(
            "table 50100 Dispatch {{ fields {{ field(1; Qty; Integer) {{}} }} }}
table 50101 Other {{ fields {{ field(1; Qty; Integer) {{}} }} }}
codeunit 50102 Factory {{ {first} {second} }}
codeunit 50103 Writer {{
    procedure RunIt(F: Codeunit Factory; T: Text; I: Integer)
    begin
        F.Pick(T).Validate(Qty, 1);
        F.Pick(I).ModifyAll(Qty, 2);
        F.Pick(Missing).Validate(Qty, 3);
    end;
}}"
        );
        std::fs::write(&file, &source).unwrap();
        let query = |line: usize| {
            let col = source.lines().nth(line - 1).unwrap().find("Qty").unwrap() + 1;
            Command::new(env!("CARGO_BIN_EXE_al-explorer"))
                .arg("field-journey")
                .arg(&file)
                .args([line.to_string(), col.to_string()])
                .arg("--json")
                .output()
                .unwrap()
        };
        for (decl, usage, kind) in [(1, 8, "modifyAll"), (2, 7, "validate")] {
            let output = query(decl);
            assert!(output.status.success(), "{output:?}");
            let json: Value = serde_json::from_slice(&output.stdout).unwrap();
            let sites = json["sites"].as_array().unwrap();
            assert_eq!(sites.len(), 2, "{json}");
            assert_eq!(sites[1]["line"], usage, "{json}");
            assert_eq!(sites[1]["kind"], kind, "{json}");
            assert_eq!(query(usage).stdout, output.stdout);
        }
        assert!(!query(9).status.success());
    }
}

#[test]
fn contextual_page_members_are_reads() {
    for name in ["Code", "Type", "Value", "Date"] {
        let page = format!(
            "page 50301 Card {{ SourceTable = Shipping.Dispatch;
            layout {{ area(Content) {{ field({name}; Rec.{name}) {{ }} }} }}
        }}"
        );
        assert_eq!(probe(&page, name), ["read"], "{name}");
    }
}

fn journey_at(source: &str, line: usize, name: &str) -> Result<Value, String> {
    use al_analysis::queries::references::journey::field_journey;
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("Probe.al");
    std::fs::write(&file, source).unwrap();
    let row = source.lines().nth(line - 1).unwrap();
    let col = row[..row.rfind(name).unwrap()].encode_utf16().count() + 1;
    field_journey(&file, line as u32, col as u32, &[])
        .map(|journey| serde_json::to_value(journey).unwrap())
}

fn site_lines(graph: &Value) -> Vec<u64> {
    graph["sites"]
        .as_array()
        .unwrap()
        .iter()
        .map(|site| site["line"].as_u64().unwrap())
        .collect()
}

#[test]
fn comments_after_dot_preserve_section_receiver() {
    for name in ["Code", "Type", "Date", "Value"] {
        let source = include_str!("fixtures/Comment.al").replace("Code", name);
        let query = |line| journey_at(&source, line, name);
        let graph = query(11).unwrap();
        assert_eq!(graph["table"], "Other", "{name}");
        assert_eq!(site_lines(&graph), [2, 10, 11]);
        assert_eq!(site_lines(&query(1).unwrap()), [1]);
        assert!(query(12).is_err());
    }
}

#[test]
fn unresolved_field_argument_never_uses_ambient_table() {
    let query = |line| journey_at(include_str!("fixtures/Ambient.al"), line, "Qty");
    assert_eq!(site_lines(&query(6).unwrap()), [6]);
    assert_eq!(site_lines(&query(1).unwrap()), [1, 9]);
    assert_eq!(site_lines(&query(2).unwrap()), [2, 10]);
    assert!(query(11).is_err());
}

#[test]
fn shadowed_record_method_takes_a_local_value() {
    let source = include_str!("fixtures/ShadowFalse.al");
    let a = "procedure Pick(I: Integer): Record Dispatch begin end;";
    let b = "procedure Pick(T: Text): Record Other begin end;";
    let reversed = source.replace(&format!("{a} {b}"), &format!("{b} {a}"));
    for text in [source, &reversed] {
        let query = |line| journey_at(text, line, "Qty");
        assert_eq!(site_lines(&query(4).unwrap()), [4]);
        assert_eq!(site_lines(&query(1).unwrap()), [1, 13]);
        assert!(query(12).is_err());
    }
}

#[test]
fn dataitem_namespace() {
    let report = r#"report 50301 R { dataset { dataitem(D; Other.Dispatch) {
        column(Shown; D.Qty) { }
        column(Bare; Qty) { }
        trigger OnAfterGetRecord() begin D.Qty := 1; D.Validate(Qty, 2); end;
    } }
        trigger OnPostReport() begin with D do Qty := 1; end;
    }"#;
    assert_eq!(probe(report, "Qty"), Vec::<String>::new());
    let report = &report.replace("D.Validate", "D /* receiver */ .Validate");
    assert_eq!(
        probe(&report.replace("Other.", "Shipping."), "Qty"),
        ["read", "read", "assignment", "validate", "assignment"]
    );
}

#[test]
fn missing_inner_receiver_does_not_bind_the_outer_record() {
    let body = "codeunit 50301 C { procedure P(D: Record Dispatch) begin with D do with M do Qty := 2; end; }";
    assert_eq!(probe(body, "Qty"), Vec::<String>::new());
}

#[test]
fn local_record_in_a_namesake_dataitem_keeps_its_own_namespace() {
    let report = r#"report 50301 R { dataset { dataitem(D; Other.Dispatch) {
        trigger OnAfterGetRecord()
        var
            Ship: Record Shipping.Dispatch;
        begin
            Ship.Qty := 1;
        end;
    } } }"#;
    assert_eq!(probe(report, "Qty"), ["assignment"]);
}

#[test]
fn missing_inner_record() {
    let body = "codeunit 50301 C { procedure P(D: Record Dispatch; M: Record Partner) begin with D do with M do Qty := 2; end; }";
    assert!(probe(body, "Qty").is_empty());
    let known =
        format!("{body} table 50302 Partner {{ fields {{ field(2; Other; Integer) {{ }} }} }}");
    assert_eq!(probe(&known, "Qty"), ["assignment"]);
}

#[test]
fn option_constant() {
    assert_eq!(
        probe(
            "codeunit 50301 C { procedure P(D: Record Dispatch) begin D.Status := D.Status::Open; D.Validate(Status, D.Status::Open); end; }",
            "Status"
        ),
        ["assignment", "validate"]
    );
}

#[test]
fn proven_value_calls() {
    assert_eq!(
        probe(
            "codeunit 50301 C { procedure P(D: Record Dispatch) begin Format(D.Qty); D.Validate(Qty, Abs(D.Qty)); D.ModifyAll(Qty, 50); Mutate(D.Qty); end; procedure Mutate(var V: Integer) begin end; }",
            "Qty"
        ),
        ["read", "validate", "read", "modifyAll", "unknown"]
    );
}

#[test]
fn implicit_validate() {
    assert_eq!(
        probe("inside:procedure P() begin Validate(Qty, 2); end;", "Qty"),
        ["validate"]
    );
}

#[test]
fn commented_receiver() {
    assert_eq!(
        probe(
            "codeunit 50301 C { procedure P(D: Record Dispatch) begin D /* comment */ .Validate(Qty, 2); end; }",
            "Qty"
        ),
        ["validate"]
    );
}

#[test]
fn shadowed_validate() {
    for receiver in ["", "D."] {
        let src = format!(
            "inside:procedure P(D: Record Dispatch) begin {receiver}Validate(Qty, 2); end; procedure Validate(var Q: Integer; V: Integer) begin end;"
        );
        assert!(!probe(&src, "Qty").iter().any(|k| k == "validate"));
    }
}

#[cfg(unix)]
#[test]
fn invalid_json_path() {
    use al_analysis::queries::references::journey::field_journey;
    use al_explorer::cli::commands::report_error;
    use std::os::unix::ffi::OsStrExt;
    use std::process::ExitCode;

    let root = tempfile::tempdir().unwrap();
    let file = root.path().join(std::ffi::OsStr::from_bytes(b"Bad\xff.al"));

    // macOS can reject the directory entry before the CLI sees it. Exercise
    // the same result and JSON error reporting on every Unix filesystem.
    let mut journey = field_journey(Path::new(DEMO), 8, 18, &[]).unwrap();
    journey.sites[0].file = file.clone();
    let error = serde_json::to_string_pretty(&journey).unwrap_err();
    assert!(error.to_string().contains("invalid UTF-8"), "{error}");
    let message = format!("Cannot encode field journey: {error}");
    assert_eq!(report_error(&message, true), ExitCode::FAILURE);

    match std::fs::copy(DEMO, &file) {
        Ok(_) => {}
        Err(e) if e.raw_os_error() == Some(libc::EILSEQ) => return,
        Err(e) => panic!("Could not copy fixture: {e}"),
    }
    let out = Command::new(env!("CARGO_BIN_EXE_al-explorer"))
        .arg("field-journey")
        .arg(file)
        .args(["8", "18", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["error"],
        message
    );
}

#[test]
fn exports_link_static_evidence_and_separate_dynamic_leads() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("Route #1 (A&B) [x]%.al");
    let source = std::fs::read_to_string(DEMO)
        .unwrap()
        .replace("Demo Routing", "Demo <script>& [x](bad)");
    std::fs::write(&file, source).unwrap();
    for flag in ["--markdown", "--svg", "--html"] {
        let output = Command::new(env!("CARGO_BIN_EXE_al-explorer"))
            .arg("field-journey")
            .arg(&file)
            .args(["8", "18", flag])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let doc = String::from_utf8(output.stdout).unwrap();
        for pos in [
            "8C18", "17C18", "29C27", "60C34", "87C40", "102C27", "39C24",
        ] {
            assert!(
                doc.contains(&format!(
                    "Route%20%231%20%28A%26B%29%20%5Bx%5D%25.al#L{pos}"
                )),
                "{doc}"
            );
        }
        for label in [
            "assignment",
            "Book",
            "validate",
            "ApplyOverride",
            "subscriber",
            "page Demo Dispatch Card",
            "report Demo Dispatch List",
            "unknown",
            "RecordRef.Field",
            "Unresolved references are omitted",
        ] {
            assert!(doc.contains(label), "{doc}");
        }
        assert!(!doc.contains("<script>") && !doc.contains(dir.path().to_str().unwrap()));
        if flag == "--markdown" {
            assert!(!doc.contains("[x](bad)"));
        } else {
            assert!(doc.contains("<svg") && doc.contains("&lt;script&gt;&amp;"));
            assert_eq!(doc.contains("<details"), flag == "--html");
        }
    }
}

#[test]
fn exports_reject_conflicts_and_invalid_selections() {
    for args in [
        &["8", "18", "--html", "--svg"][..],
        &["8", "18", "--markdown", "--json"],
        &["8", "18", "--svg", "--compact"],
        &["8", "18", "--html", "--fields", "sites"],
        &["100", "25", "--html"],
        &["8", "18", "--svg", "--ask-tenant"],
    ] {
        let output = run(args);
        assert!(!output.status.success(), "{args:?}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("<svg"));
    }
}

fn write_extra_reference(extra: &Path) {
    std::fs::write(
        extra,
        r#"codeunit 50212 Extra
{
    procedure CopyValue(D: Record "Demo Dispatch")
    begin
        D."Route Code" := 'TEST';
    end;
}"#,
    )
    .unwrap();
}

#[test]
fn source_dirs_match_explicit_files_across_overlapping_trees() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let table = "App/Tables/Dispatch.AL";
    let writer = "Other/Nested/Extra #1.aL";
    for name in [
        "App/Tables",
        "Other/Nested",
        "Other/.cache",
        "Other/target",
        "Other/node_modules",
    ] {
        std::fs::create_dir_all(root.join(name)).unwrap();
    }
    std::fs::copy(DEMO, root.join(table)).unwrap();
    write_extra_reference(&root.join(writer));
    std::fs::write(
        root.join("Card.al"),
        r#"page 50213 Card {
        SourceTable = "Demo Dispatch";
        layout { area(Content) { field(Route; Rec."Route Code") {} } }
    }"#,
    )
    .unwrap();
    // Each accidental inclusion would make the declaration ambiguous.
    for name in [
        "Duplicate.al",
        "Other/.cache/X.al",
        "Other/target/X.al",
        "Other/node_modules/X.al",
        "Other/X.al.bak",
    ] {
        std::fs::copy(DEMO, root.join(name)).unwrap();
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("../Duplicate.al", root.join("Other/Link.al")).unwrap();
        std::fs::create_dir(root.join("Outside")).unwrap();
        std::fs::copy(DEMO, root.join("Outside/Other.al")).unwrap();
        std::os::unix::fs::symlink("../Outside", root.join("Other/Linked")).unwrap();
    }
    let explicit = [table, "8", "18", writer, "Card.al"];
    let folders = [
        writer,
        "5",
        "11",
        "Card.al",
        "--source-dir",
        "App",
        "--source-dir",
        "Other",
        "--source-dir",
        "App/Tables",
    ];
    for format in FORMATS {
        let expected = journey_in(root, &explicit, format);
        assert!(expected.status.success(), "{expected:?}");
        let actual = journey_in(root, &folders, format);
        assert!(actual.status.success(), "{actual:?}");
        assert_eq!(actual.stdout, expected.stdout, "{format:?}");
        if *format == ["--json"] {
            let graph: Value = serde_json::from_slice(&actual.stdout).unwrap();
            assert_eq!(graph["sites"].as_array().unwrap().len(), 8, "{graph}");
        }
        if *format == ["--html"] {
            let html = String::from_utf8(actual.stdout).unwrap();
            assert!(html.contains("Other/Nested/Extra%20%231.aL#L5C11"));
        }
    }
    let declaration = journey_in(
        root,
        &[
            table,
            "8",
            "18",
            "--source-dir",
            "App",
            "--source-dir",
            "Other",
        ],
        &["--json"],
    );
    let expected = journey_in(root, &[table, "8", "18", writer], &["--json"]);
    assert!(declaration.status.success(), "{declaration:?}");
    assert_eq!(declaration.stdout, expected.stdout);
}

#[test]
fn source_dir_errors_preserve_offline_and_output_contracts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::copy(DEMO, root.join("Dispatch.al")).unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    let query = |path: &str, flags: &[&str]| {
        journey_in(
            root,
            &["Dispatch.al", "8", "18", "--source-dir", path],
            flags,
        )
    };
    let error = |output: Output| {
        assert!(!output.status.success(), "{output:?}");
        let json: Value = serde_json::from_slice(&output.stdout).unwrap();
        json["error"].as_str().unwrap().to_owned()
    };
    for path in ["missing", "Dispatch.al"] {
        let message = error(query(path, &["--compact"]));
        assert!(
            message.contains(&format!("cannot read source directory '{path}'")),
            "{message}"
        );
        let plain = query(path, &["--markdown"]);
        assert!(!plain.status.success() && plain.stdout.is_empty());
        assert!(String::from_utf8_lossy(&plain.stderr).contains(&message));
    }
    assert!(error(query("missing", &["--ask-tenant", "--json"])).contains("runs offline"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = root.join("src");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&path).is_err() {
            assert!(
                error(query("src", &["--json"])).contains("cannot read source directory 'src'")
            );
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let bad = root.join("src/Bad.al");
    std::fs::write(&bad, [0xff, 0x80, 0x80]).unwrap();
    assert!(error(query("src", &["--json"])).contains("Bad.al"));
    std::fs::copy(DEMO, bad).unwrap();
    assert_eq!(
        error(query("src", &["--json"])),
        "Ambiguous or missing table Demo Dispatch"
    );
}

#[test]
fn links_are_relative_to_the_declaration_even_from_another_directory() {
    let dir = tempfile::tempdir().unwrap();
    let tables = dir.path().join("Tables");
    std::fs::create_dir(&tables).unwrap();
    let file = tables.join("Dispatch.al");
    std::fs::copy(DEMO, &file).unwrap();
    let extra = dir.path().join("Café #2.al");
    write_extra_reference(&extra);
    let out = Command::new(env!("CARGO_BIN_EXE_al-explorer"))
        .current_dir(dir.path())
        .args([
            "field-journey",
            "Tables/Dispatch.al",
            "8",
            "18",
            "Café #2.al",
            "--html",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let html = String::from_utf8(out.stdout).unwrap();
    assert!(
        html.contains(r#"href="./../Caf%C3%A9%20%232.al#L5C11""#),
        "{html}"
    );
    assert!(html.contains(r#"href="./Dispatch.al#L8C18""#));
    assert_eq!(html.matches("<details ").count(), 8);
    assert_eq!(html.matches("<path ").count(), 8); // trunk + seven bound sites
    assert!(!html.contains("<script") && !html.contains("file://"));
}

fn export_from(root: &std::path::Path, file: &str, extras: &[&str], flag: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_al-explorer"))
        .current_dir(root)
        .args(["field-journey", file, "8", "18"])
        .args(extras)
        .arg(flag)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[cfg(unix)]
#[test]
fn export_beside_symlink_never_points_to_namesake() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("Tables")).unwrap();
    std::fs::copy(DEMO, root.join("Tables/Dispatch.al")).unwrap();
    std::fs::write(root.join("Dispatch.al"), "// unrelated").unwrap();
    std::os::unix::fs::symlink("Tables/Dispatch.al", root.join("DispatchLink.al")).unwrap();
    for flag in ["--svg", "--markdown", "--html"] {
        let doc = export_from(root, "DispatchLink.al", &[], flag);
        assert_eq!(doc.matches("./Tables/Dispatch.al#L").count(), 7, "{doc}");
        assert!(!doc.contains("./Dispatch.al#L"));
    }
}

#[cfg(unix)]
#[test]
fn export_beside_symlinked_directory_uses_the_entered_url() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("Project/Sources")).unwrap();
    std::fs::create_dir_all(root.join("Project/Tables")).unwrap();
    std::fs::create_dir(root.join("Tables")).unwrap();
    std::fs::copy(DEMO, root.join("Project/Tables/Dispatch.al")).unwrap();
    std::fs::write(root.join("Tables/Dispatch.al"), "// unrelated").unwrap();
    std::os::unix::fs::symlink("Project/Sources", root.join("Alias")).unwrap();
    std::os::unix::fs::symlink("../Tables/Dispatch.al", root.join("Alias/Dispatch.al")).unwrap();

    for input in ["Alias/Dispatch.al", "Tables/../Alias/Dispatch.al"] {
        for flag in ["--svg", "--markdown", "--html"] {
            let doc = export_from(&root, input, &[], flag);
            assert_eq!(
                doc.matches("./../Project/Tables/Dispatch.al#L").count(),
                7,
                "{doc}"
            );
        }
    }
}

fn source_links<'a>(doc: &'a str, flag: &str) -> Vec<&'a str> {
    let (start, end) = if flag == "--markdown" {
        ("](", ')')
    } else {
        ("href=\"", '"')
    };
    doc.split(start)
        .skip(1)
        .map(|part| part.split_once(end).unwrap().0)
        .filter(|link| !link.starts_with('#'))
        .collect()
}

#[cfg(unix)]
#[test]
fn export_rebases_nested_alias_without_disclosing_profile() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile = root.join("PrivateProfile");
    std::fs::create_dir_all(profile.join("Project/Sources")).unwrap();
    std::fs::create_dir_all(profile.join("Project/Tables")).unwrap();
    std::fs::create_dir(profile.join("Tables")).unwrap();
    let source = profile.join("Project/Tables/Dispatch.al");
    std::fs::copy(DEMO, &source).unwrap();
    std::fs::write(profile.join("Tables/Dispatch.al"), "// namesake").unwrap();
    symlink("PrivateProfile", root.join("EnteredProfile")).unwrap();
    symlink("Project/Sources", profile.join("Alias")).unwrap();
    symlink("../Tables/Dispatch.al", profile.join("Alias/Dispatch.al")).unwrap();
    let base = url::Url::from_directory_path(root.join("EnteredProfile/Alias")).unwrap();
    for flag in ["--markdown", "--html", "--svg"] {
        let doc = export_from(root, "EnteredProfile/Alias/Dispatch.al", &[], flag);
        assert!(!doc.contains("Profile"), "{doc}");
        let links = source_links(&doc, flag);
        assert_eq!(links.len(), 7);
        for link in links {
            assert_eq!(
                link.split_once('#').unwrap().0,
                "./../Project/Tables/Dispatch.al"
            );
            let resolved = base.join(link).unwrap().to_file_path().unwrap();
            assert_eq!(
                resolved.canonicalize().unwrap(),
                source.canonicalize().unwrap()
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn export_refuses_to_disclose_an_external_source_but_json_keeps_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("App")).unwrap();
    std::fs::write(root.join("App/app.json"), "{}").unwrap();
    let source = root.join("PrivateProfile.al");
    std::fs::copy(DEMO, &source).unwrap();
    std::os::unix::fs::symlink("../PrivateProfile.al", root.join("App/Dispatch.al")).unwrap();
    let invoke = |flag| {
        Command::new(env!("CARGO_BIN_EXE_al-explorer"))
            .current_dir(root)
            .args(["field-journey", "App/Dispatch.al", "8", "18", flag])
            .output()
            .unwrap()
    };
    for flag in ["--markdown", "--html", "--svg"] {
        let output = invoke(flag);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("PrivateProfile"));
    }
    let output = invoke("--json");
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        reported_file(&report["sites"][0]),
        source.canonicalize().unwrap()
    );
}

#[test]
fn export_keeps_links_short_through_an_alternate_ancestor_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let project = root.join("Project");
    std::fs::create_dir_all(project.join("Tables")).unwrap();
    let source = project.join("Tables/Dispatch.al");
    std::fs::copy(DEMO, &source).unwrap();
    let extra = project.join("Café #2.al");
    write_extra_reference(&extra);
    // Model a Windows case alias on Unix without requiring a case-insensitive mount.
    #[cfg(unix)]
    if !root.join("PROJECT").exists() {
        std::os::unix::fs::symlink("Project", root.join("PROJECT")).unwrap();
    }
    let input = "PROJECT/Tables/Dispatch.al";
    let base = url::Url::from_directory_path(root.join("PROJECT/Tables")).unwrap();
    for flag in ["--markdown", "--svg", "--html"] {
        let doc = export_from(root, input, &["PROJECT/Café #2.al"], flag);
        assert_eq!(doc.matches("./Dispatch.al#L").count(), 7);
        let links = source_links(&doc, flag);
        assert_eq!(links.len(), 8);
        assert!(links.contains(&"./Dispatch.al#L8C18"));
        assert!(links.contains(&"./../Caf%C3%A9%20%232.al#L5C11"));
        for link in links {
            let target = match link.split_once('#').unwrap().0 {
                "./Dispatch.al" => &source,
                "./../Caf%C3%A9%20%232.al" => &extra,
                _ => panic!("unexpected source link: {link}"),
            };
            let resolved = base.join(link).unwrap().to_file_path().unwrap();
            assert_eq!(
                resolved.canonicalize().unwrap(),
                target.canonicalize().unwrap()
            );
        }
    }
}

#[test]
fn export_markdown_names_do_not_form_gfm_autolinks() {
    let dir = tempfile::tempdir().unwrap();
    let src = std::fs::read_to_string(DEMO)
        .unwrap()
        .replace("Demo Routing", "www.example.test")
        .replace("Demo Dispatch Card", "https://example.test")
        .replace("Demo Dispatch List", "user@example.test");
    std::fs::write(dir.path().join("Dispatch.al"), src).unwrap();
    let doc = export_from(dir.path(), "Dispatch.al", &[], "--markdown");
    for name in ["www.", "https:", "user@"] {
        assert!(!doc.contains(name), "{doc}");
    }
    assert_eq!(doc.matches("](./Dispatch.al#L").count(), 7);
}

#[test]
fn export_diagram_allows_two_cells_per_wide_glyph() {
    let dir = tempfile::tempdir().unwrap();
    let name = "運送".repeat(15);
    let procedure = "変更".repeat(15);
    let src = std::fs::read_to_string(DEMO)
        .unwrap()
        .replace("Demo Routing", &name)
        .replace("ApplyOverride", &format!("\"{procedure}\""));
    std::fs::write(dir.path().join("Dispatch.al"), src).unwrap();
    for flag in ["--html", "--svg"] {
        let doc = export_from(dir.path(), "Dispatch.al", &[], flag);
        assert!(
            doc.contains(&format!("{name}.{procedure} [subscriber]")),
            "{doc}"
        );
        let width: usize = doc
            .split_once("viewBox=\"0 0 ")
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(width >= 56 + 60 * 16 + 34 * 9, "{width}");
    }
}

#[test]
fn export_identifies_same_named_dynamic_sources() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::copy(DEMO, root.join("Dispatch.al")).unwrap();
    for (id, name) in [(50201, "First"), (50202, "Second")] {
        std::fs::create_dir(root.join(name)).unwrap();
        std::fs::write(
            root.join(name).join("Shared.al"),
            format!(
                r#"codeunit {id} "{name} Import"
{{
    procedure ImportValue(Target: RecordRef; Number: Integer)
    var
        Slot: FieldRef;
    begin
        Slot := Target.Field(Number);
    end;
}}"#
            ),
        )
        .unwrap();
    }
    for flag in ["--svg", "--html", "--markdown"] {
        let doc = export_from(
            root,
            "Dispatch.al",
            &["First/Shared.al", "Second/Shared.al"],
            flag,
        );
        for name in ["First", "Second"] {
            assert!(doc.contains(&format!("{name}/Shared.al:7:24")), "{doc}");
        }
    }
}

#[test]
fn output_from_use_rebases_every_link_and_preserves_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for folder in ["Tables", "Uses", "First #1", "Second", "Reports #2/Detail"] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
    }
    std::fs::write(root.join("app.json"), "{}").unwrap();
    std::fs::write(
        root.join("Tables/Dispatch.al"),
        "table 50300 Dispatch { fields { field(1; Qty; Integer) {} } }",
    )
    .unwrap();
    for (i, (path, action)) in [
        ("Uses/Card.al", "Message('%1', D.Qty);"),
        ("First #1/A & B.al", "D.Qty := 1;"),
        ("Second/Book.al", "D.Validate(Qty, 2);"),
    ]
    .iter()
    .enumerate()
    {
        std::fs::write(root.join(path), format!(
            "codeunit 5031{i} Handler{i} {{\nprocedure Run(D: Record Dispatch)\nbegin\n{action}\nend;\n}}"
        )).unwrap();
    }
    let args = ["Card.al", "4", "17", "--source-dir", ".."];
    for (flag, ext) in [("--markdown", "md"), ("--svg", "svg"), ("--html", "html")] {
        let out = format!("../Reports #2/Detail/Qty #1.{ext}");
        let run = |options: &[&str]| journey_in(&root.join("Uses"), &args, options);
        let saved = run(&[flag, "--output", &out]);
        assert!(
            saved.status.success() && saved.stdout.is_empty(),
            "{saved:?}"
        );
        let report = root.join("Uses").join(&out).canonicalize().unwrap();
        let doc = std::fs::read_to_string(&report).unwrap();
        let base = url::Url::from_file_path(&report).unwrap();
        let links = source_links(&doc, flag);
        assert_eq!(links.len(), 4, "{doc}");
        assert!(
            doc.contains("./../../First%20%231/A%20%26%20B.al#L4C3"),
            "{doc}"
        );
        for (file, line, col) in [
            ("Tables/Dispatch.al", 1, 42),
            ("Uses/Card.al", 4, 17),
            ("First #1/A & B.al", 4, 3),
            ("Second/Book.al", 4, 12),
        ] {
            let target = root.join(file).canonicalize().unwrap();
            let fragment = format!("L{line}C{col}");
            // File URLs omit the verbatim prefix of canonical Windows paths.
            let expected = url::Url::from_file_path(&target)
                .unwrap()
                .to_file_path()
                .unwrap();
            assert!(
                links.iter().any(|link| {
                    let url = base.join(link).unwrap();
                    url.fragment() == Some(fragment.as_str())
                        && url.to_file_path().unwrap() == expected
                        && expected.canonicalize().unwrap() == target
                }),
                "{file} {fragment}: {links:?}"
            );
            assert!(
                doc.replace("\\#", "#").contains(&format!(
                    "../../{}:{line}:{col}",
                    file.replace('&', "&amp;")
                )),
                "{doc}"
            );
        }
        let stdout = run(&[flag]);
        let beside = root.join(format!("Tables/report.{ext}"));
        let saved = run(&[flag, "--output", beside.to_str().unwrap()]);
        assert!(
            stdout.status.success() && saved.status.success(),
            "{stdout:?} {saved:?}"
        );
        assert_eq!(std::fs::read(beside).unwrap(), stdout.stdout);
        assert!(stdout.stdout.ends_with(b"\n"));
    }
}

#[test]
fn output_accepts_normalised_parents_but_requires_a_report_filename() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let reports = root.join("Reports");
    std::fs::create_dir(&reports).unwrap();
    std::fs::copy(DEMO, root.join("Table.al")).unwrap();
    let run = |path: &str| {
        journey_in(
            root,
            &["Table.al", "8", "18"],
            &["--markdown", "--output", path],
        )
    };
    for path in [
        "Reports/app.json",
        "Reports/App.JSON",
        "Reports/new.md/",
        "Reports/new.md/.",
    ] {
        let result = run(path);
        assert!(
            !result.status.success() && result.stdout.is_empty(),
            "{path}: {result:?}"
        );
        assert_eq!(std::fs::read_dir(&reports).unwrap().count(), 0);
    }
    for path in [
        "Reports//first.md",
        "Reports/./second.md",
        "Reports/third.md",
    ] {
        let result = run(path);
        assert!(
            result.status.success() && result.stdout.is_empty(),
            "{path}: {result:?}"
        );
        assert!(
            std::fs::read_to_string(root.join(path))
                .unwrap()
                .contains("./../Table.al#L8C18")
        );
    }
}

#[cfg(windows)]
#[test]
fn output_accepts_windows_case_normalisation_but_rejects_junction_ancestors() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join(r"Reports\Detail")).unwrap();
    std::fs::copy(DEMO, root.join("Table.al")).unwrap();
    let run = |path: &str| {
        journey_in(
            root,
            &["Table.al", "8", "18"],
            &["--markdown", "--output", path],
        )
    };
    let saved = run(r"reports\Detail\first.md");
    assert!(saved.status.success(), "{saved:?}");
    assert!(
        std::fs::read_to_string(root.join(r"Reports\Detail\first.md"))
            .unwrap()
            .contains("./../../Table.al#L8C18")
    );

    // A junction needs no symlink privilege and exercises a non-symlink reparse point.
    let junction = Command::new("cmd.exe")
        .current_dir(root)
        .args(["/D", "/C", "mklink", "/J", "Alias", "Reports"])
        .output()
        .unwrap();
    assert!(junction.status.success(), "{junction:?}");
    let refused = run(r"Alias\Detail\second.md");
    assert!(
        !refused.status.success() && refused.stdout.is_empty(),
        "{refused:?}"
    );
    assert!(String::from_utf8_lossy(&refused.stderr).contains("symlink aliases"));
    assert!(!root.join(r"Reports\Detail\second.md").exists());
}

#[test]
fn output_requires_a_document_and_a_new_in_project_destination() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("App/Other")).unwrap();
    std::fs::write(root.join("App/app.json"), "{}").unwrap();
    std::fs::write(root.join("App/Other/app.json"), "{}").unwrap();
    std::fs::copy(DEMO, root.join("App/Table.al")).unwrap();
    std::fs::write(root.join("App/keep.md"), "keep").unwrap();
    let args = ["App/Table.al", "8", "18"];
    let help = journey_in(root, &["--help"], &[]);
    assert!(help.status.success());
    assert!(
        String::from_utf8(help.stdout)
            .unwrap()
            .contains("--output <PATH>")
    );
    for options in [
        &["--output", "App/new.md"][..],
        &["--json", "--output", "App/new.md"],
        &["--compact", "--output", "App/new.md"],
        &["--html", "--json", "--output", "App/new.md"],
        &["--markdown", "--compact", "--output", "App/new.md"],
        &["--markdown", "--svg", "--output", "App/new.md"],
        &["--svg", "--output"],
        &["--svg", "--output", "App/missing/new.svg"],
        &["--svg", "--output", "App/../outside.svg"],
        &["--svg", "--output", "App/Other/new.svg"],
        &["--svg", "--output", "App/Table.al"],
        &["--html", "--output", "App/new.AL"],
        &["--markdown", "--output", "App/keep.md"],
        &["--markdown", "--output", "App/new.md/"],
    ] {
        let result = journey_in(root, &args, options);
        assert!(!result.status.success(), "{options:?} {result:?}");
    }
    write_extra_reference(&root.join("Outside.al"));
    let result = journey_in(
        root,
        &args,
        &["Outside.al", "--html", "--output", "App/report.html"],
    );
    assert!(
        !result.status.success() && result.stdout.is_empty(),
        "{result:?}"
    );
    assert_eq!(std::fs::read_dir(root).unwrap().count(), 2);
    assert_eq!(std::fs::read_dir(root.join("App")).unwrap().count(), 4);
    assert_eq!(
        std::fs::read_dir(root.join("App/Other")).unwrap().count(),
        1
    );
    assert_eq!(
        std::fs::read(root.join("App/Table.al")).unwrap(),
        std::fs::read(DEMO).unwrap()
    );
    assert_eq!(std::fs::read(root.join("App/keep.md")).unwrap(), b"keep");
}

#[test]
fn output_cannot_expand_a_working_directory_scope_to_the_app_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let cwd = root.join("Sources");
    std::fs::create_dir_all(cwd.join("Tables")).unwrap();
    std::fs::write(root.join("app.json"), "{}").unwrap();
    std::fs::copy(DEMO, cwd.join("Tables/Table.al")).unwrap();
    write_extra_reference(&root.join("Writer.al"));
    for args in [
        &["Tables/Table.al", "8", "18", "--output", "../report.md"][..],
        &[
            "Tables/Table.al",
            "8",
            "18",
            "../Writer.al",
            "--output",
            "report.md",
        ],
        &["Tables/Table.al", "999", "18", "--output", "report.md"],
    ] {
        let failed = journey_in(&cwd, args, &["--markdown"]);
        assert!(
            !failed.status.success() && failed.stdout.is_empty(),
            "{failed:?}"
        );
    }
    assert!(!root.join("report.md").exists());
    assert!(!cwd.join("report.md").exists());
}

#[cfg(unix)]
#[test]
fn output_refuses_symlink_destinations_and_resolves_source_aliases() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("Reports")).unwrap();
    std::fs::copy(DEMO, root.join("Table.al")).unwrap();
    symlink("Table.al", root.join("Alias.al")).unwrap();
    symlink("Reports", root.join("Alias")).unwrap();
    symlink("../Table.al", root.join("Reports/existing")).unwrap();
    symlink("missing", root.join("Reports/dangling")).unwrap();
    let run = |path: &str| journey_in(root, &["Alias.al", "8", "18"], &["--svg", "--output", path]);
    for path in ["Reports/existing", "Reports/dangling", "Alias/new.svg"] {
        let failed = run(path);
        assert!(
            !failed.status.success() && failed.stdout.is_empty(),
            "{failed:?}"
        );
        assert!(String::from_utf8_lossy(&failed.stderr).contains("--output"));
    }
    assert!(root.join("Reports/existing").is_symlink());
    assert!(root.join("Reports/dangling").is_symlink());
    assert_eq!(std::fs::read_dir(root.join("Reports")).unwrap().count(), 2);
    let saved = run("Reports/new.svg");
    assert!(saved.status.success(), "{saved:?}");
    let svg = std::fs::read_to_string(root.join("Reports/new.svg")).unwrap();
    assert_eq!(svg.matches("./../Table.al#L").count(), 7);
}

#[test]
fn dispatch_callers_are_separate_and_link_the_action() {
    let default: Value = serde_json::from_slice(&run(&["8", "18", "--json"]).stdout).unwrap();
    assert!(default.get("callers").is_none());
    let mut graph: Value =
        serde_json::from_slice(&run(&["17", "21", "--callers", "--compact"]).stdout).unwrap();
    let calls = graph.as_object_mut().unwrap().remove("callers").unwrap();
    assert_eq!(graph, default);
    assert_eq!(calls.as_array().unwrap().len(), 1, "{calls}");
    let edge = &calls[0];
    assert_eq!(edge["object"], "page Demo Dispatch Card");
    assert_eq!(edge["procedure"], "OnAction");
    assert_eq!(edge["line"], 74);
    assert_eq!(edge["column"], 29);
    assert_eq!(edge["writer"]["object"], "codeunit Demo Routing");
    assert_eq!(edge["writer"]["procedure"], "Book");
    assert_eq!(edge["writer"]["line"], 15);
    assert_eq!(edge["writer"]["column"], 15);
    assert_eq!(reported_file(edge), Path::new(DEMO).canonicalize().unwrap());
    assert_eq!(reported_file(&edge["writer"]), reported_file(edge));
    for flag in ["--markdown", "--html", "--svg", ""] {
        let mut args = vec!["8", "18", "--callers"];
        if !flag.is_empty() {
            args.push(flag);
        }
        let output = run(&args);
        assert!(output.status.success(), "{output:?}");
        let doc = String::from_utf8(output.stdout).unwrap();
        assert!(
            doc.contains("caller · page Demo Dispatch Card.OnAction → codeunit Demo Routing.Book"),
            "{doc}"
        );
        if flag.is_empty() {
            assert!(doc.contains("Dispatch.al:74:29"));
        } else {
            assert!(source_links(&doc, flag).contains(&"./Dispatch.al#L74C29"));
        }
    }
}

#[test]
fn only_resolved_calls_to_the_writing_overload_are_included() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::create_dir(root.join("reports")).unwrap();
    std::fs::write(root.join("app.json"), "{}").unwrap();
    std::fs::write(root.join("Dispatch.al"), std::fs::read(DEMO).unwrap()).unwrap();
    std::fs::write(
        root.join("src/Writers.al"),
        r#"codeunit 50200 Routes {
    procedure Save(D: Record "Demo Dispatch")
    begin
        D.Validate("Route Code", 'A');
        D.Validate("Route Code", 'B');
        Save(D);
    end;
    procedure Save() begin end;
    procedure Batch(D: Record "Demo Dispatch")
    begin D.ModifyAll("Route Code", 'C'); end;
    procedure Ambiguous(D: Record "Demo Dispatch")
    begin D."Route Code" := 'D'; end;
    procedure Ambiguous(V: Integer) begin end;
}
codeunit 50201 Decoy {
    procedure Save(D: Record "Demo Dispatch") begin end;
    procedure LocalCall(D: Record "Demo Dispatch") begin Save(D); end;
}"#,
    )
    .unwrap();
    let prefix = "        /* 🚚 */ Alias.";
    let source = format!(
        r#"codeunit 50202 Client {{
    procedure Go(D: Record "Demo Dispatch")
    var Alias: Codeunit Routes; Other: Codeunit Decoy; Missing: Codeunit Absent;
    begin
{prefix}Save(D);
        Alias.Batch(D);
        Alias.Save();
        Other.Save(D);
        Missing.Save(D);
        Alias.Ambiguous(D);
        Alias.Batch();
        Save(D);
        // Alias.Save(D);
        Message('Alias.Save(D)');
    end;
    procedure Wrapper(D: Record "Demo Dispatch") begin Go(D); end;
    procedure Broken(D: Record "Demo Dispatch")
    var R: Codeunit Routes; R: Codeunit Decoy;
    begin R.Save(D); end;
}}"#
    );
    std::fs::write(root.join("src/Call #1.al"), source).unwrap();
    let args = [
        "Dispatch.al",
        "8",
        "18",
        "--source-dir",
        "src",
        "--callers",
        "src/Writers.al",
    ];
    let output = journey_in(root, &args, &["--json"]);
    assert!(output.status.success(), "{output:?}");
    let graph: Value = serde_json::from_slice(&output.stdout).unwrap();
    let edges = graph["callers"].as_array().unwrap();
    let actual: Vec<_> = edges
        .iter()
        .map(|e| {
            (
                e["procedure"].as_str().unwrap(),
                e["line"].as_u64().unwrap(),
                e["writer"]["procedure"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        actual,
        [
            ("OnAction", 74, "Book"),
            ("Go", 5, "Save"),
            ("Go", 6, "Batch"),
            ("Save", 6, "Save")
        ],
        "{graph}"
    );
    let col = prefix.encode_utf16().count() + 1;
    assert_eq!(edges[1]["column"], col);
    assert_eq!(
        reported_file(&edges[1]["writer"]),
        root.join("src/Writers.al").canonicalize().unwrap()
    );
    for flag in ["--markdown", "--html", "--svg"] {
        let path = format!("reports/test.{}", &flag[2..]);
        let output = journey_in(root, &args, &[flag, "--output", &path]);
        assert!(
            output.status.success() && output.stdout.is_empty(),
            "{output:?}"
        );
        let doc = std::fs::read_to_string(root.join(path)).unwrap();
        assert!(
            source_links(&doc, flag)
                .contains(&format!("./../src/Call%20%231.al#L5C{col}").as_str()),
            "{doc}"
        );
    }
}

#[test]
fn duplicate_receiver_objects_do_not_choose_the_first_writer() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Dispatch.al"), std::fs::read(DEMO).unwrap()).unwrap();
    std::fs::write(
        dir.path().join("Other.al"),
        r#"codeunit 50203 "Demo Routing" {
        procedure Book(D: Record "Demo Dispatch") begin end;
    }"#,
    )
    .unwrap();
    let output = journey_in(
        dir.path(),
        &["Dispatch.al", "8", "18", "Other.al"],
        &["--callers", "--json"],
    );
    assert!(output.status.success(), "{output:?}");
    let graph: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(graph["callers"], serde_json::json!([]));
}

#[test]
fn field_arguments_and_ambiguous_receivers_are_not_writer_calls() {
    let source = r#"table 50100 Goods { fields { field(1; Qty; Integer) {} field(2; Price; Integer) {} } }
codeunit 50101 Worker {
    procedure Price(): Integer
    var G: Record Goods;
    begin G.Qty := 1; exit(10); end;
    procedure Go(G: Record Goods)
    var A: Codeunit Worker;
    begin
        G.Validate(Price, Price());
        G.SetRange(Price, 7);
        A.Price();
    end;
}
codeunit 50102 Worker { procedure Price(): Integer begin exit(42); end; }"#;
    assert_eq!(writer_calls(source, "1", "39"), [(9, 27, 3)]);
}

fn writer_calls(source: &str, line: &str, col: &str) -> Vec<(u64, u64, u64)> {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Test.al"), source).unwrap();
    let output = journey_in(
        dir.path(),
        &["Test.al", line, col],
        &["--callers", "--compact"],
    );
    assert!(output.status.success(), "{output:?}");
    let graph: Value = serde_json::from_slice(&output.stdout).unwrap();
    graph["callers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|edge| {
            (
                edge["line"].as_u64().unwrap(),
                edge["column"].as_u64().unwrap(),
                edge["writer"]["line"].as_u64().unwrap(),
            )
        })
        .collect()
}

#[test]
fn writer_overloads_include_the_base_and_all_visible_extensions() {
    let source = r#"table 50100 Goods {
    fields { field(1; Qty; Integer) {} }
    procedure Save(N: Integer) begin Rec.Qty := N; end;
}
tableextension 50102 SecondExt extends Goods {
    procedure Save(N: Integer; X: Integer) begin Rec.Qty := N + X; end;
}
codeunit 50103 Driver {
    procedure Go(G: Record Goods)
    begin
        G.Save(1);
        G.Save(2, 3);
    end;
}"#;
    assert_eq!(writer_calls(source, "2", "23"), [(11, 11, 3), (12, 11, 6)]);
    let competing = format!(
        "{source}\ntableextension 50104 ThirdExt extends Goods {{ procedure Save(T: Text; X: Integer) begin end; }}"
    );
    assert_eq!(writer_calls(&competing, "2", "23"), [(11, 11, 3)]);
}

#[test]
fn an_extension_without_its_base_does_not_resolve_a_call() {
    let source = r#"table 50100 Goods { fields { field(1; Qty; Integer) {} } }
tableextension 50102 SecondExt extends Missing {
    procedure Save(G: Record Goods) begin G.Qty := 1; end;
}
codeunit 50103 Driver {
    procedure Go(G: Record Goods; M: Record Missing) begin M.Save(G); end;
}"#;
    assert!(writer_calls(source, "1", "39").is_empty());
}

#[test]
fn caller_values_respect_literal_syntax_and_the_outer_receiver() {
    let source = r#"table 50100 Goods { fields { field(1; Qty; Integer) {} field(2; Price; Integer) {} } }
codeunit 50101 Worker {
    local procedure "2026"(): Integer var G: Record Goods; begin G.Qty := 1; exit(7); end;
    local procedure Price(): Integer var G: Record Goods; begin G.Qty := 1; exit(7); end;
    procedure Go(H: Codeunit Helper; G: Record Goods)
    begin
        Message('%1', 2026);
        Message('%1', "2026"());
        H.Validate(Price);
        H.Validate(Price());
        G.Validate(Price, 5);
    end;
}
codeunit 50102 Helper { procedure Validate(N: Integer) begin end; }"#;
    assert_eq!(
        writer_calls(source, "1", "39"),
        [(8, 23, 3), (9, 20, 4), (10, 20, 4)]
    );
}

#[test]
fn caller_chain_requires_a_unique_factory() {
    let source = r#"table 50100 Goods { fields { field(1; Qty; Integer) {} } }
codeunit 50101 Worker {
    procedure Save(G: Record Goods) begin G.Qty := 1; end;
}
codeunit 50102 Factory { procedure Pick(): Codeunit Worker var W: Codeunit Worker; begin exit(W); end; }
codeunit 50103 Driver {
    procedure Go(G: Record Goods; F: Codeunit Factory)
    begin
        F.Pick().Save(G);
    end;
}"#;
    assert_eq!(writer_calls(source, "1", "39"), [(9, 18, 3)]);
    let ambiguous = format!(
        "{source}\ncodeunit 50104 Factory {{ procedure Pick(): Codeunit Driver var D: Codeunit Driver; begin exit(D); end; }}"
    );
    assert!(writer_calls(&ambiguous, "1", "39").is_empty());
}

#[test]
fn caller_bare_table_method_checks_competing_extensions() {
    let source = r#"table 50100 Goods {
    fields { field(1; Qty; Integer) {} }
    procedure Save(T: Text) begin end;
}
tableextension 50101 Additional extends Goods {
    procedure Save(N: Integer) begin Rec.Qty := N; end;
    procedure Go()
    begin
        Save('abc');
        Rec.Save('abc');
    end;
}"#;
    assert!(writer_calls(source, "2", "23").is_empty());
    assert_eq!(
        writer_calls(
            &source
                .replace("Save(T: Text)", "Save()")
                .replace("Save('abc')", "Save(1)"),
            "2",
            "23"
        ),
        [(9, 9, 6), (10, 13, 6)]
    );
}

#[test]
fn caller_qualified_and_literal_dotted_receivers_are_distinct() {
    let dir = tempfile::tempdir().unwrap();
    for (file, source) in [
        (
            "Goods.al",
            "namespace Alpha;\ntable 50100 Goods { fields { field(1; Qty; Integer) {} } }",
        ),
        (
            "Alpha.al",
            r#"namespace Alpha;
codeunit 50101 "Beta.Worker" { procedure Save(G: Record Goods) begin G.Qty := 1; end; }"#,
        ),
        (
            "Beta.al",
            "namespace Beta; using Alpha; codeunit 50102 Worker { procedure Save(G: Record Goods) begin G.Qty := 2; end; }",
        ),
        (
            "Caller.al",
            r#"namespace Client;
using Alpha;
codeunit 50103 Driver {
    procedure Go(G: Record Goods; Qualified: Codeunit Beta.Worker; Quoted: Codeunit "Beta.Worker")
    begin
        Qualified.Save(G);
        Quoted.Save(G);
    end;
}"#,
        ),
    ] {
        std::fs::write(dir.path().join(file), source).unwrap();
    }
    let output = journey_in(
        dir.path(),
        &["Goods.al", "2", "39", "--source-dir", "."],
        &["--callers", "--compact"],
    );
    assert!(output.status.success(), "{output:?}");
    let graph: Value = serde_json::from_slice(&output.stdout).unwrap();
    let edges = graph["callers"].as_array().unwrap();
    assert_eq!(edges.len(), 2, "{graph}");
    for (edge, file) in edges.iter().zip(["Beta.al", "Alpha.al"]) {
        assert_eq!(
            reported_file(&edge["writer"]),
            dir.path().join(file).canonicalize().unwrap()
        );
    }
}

fn integrated_graph(root: &Path, file: &str, line: usize) -> Value {
    let text = std::fs::read_to_string(root.join(file)).unwrap();
    let col = text.lines().nth(line - 1).unwrap().find("Qty").unwrap() + 1;
    let out = journey_in(
        root,
        &[
            file,
            &line.to_string(),
            &col.to_string(),
            "--source-dir",
            ".",
        ],
        &["--compact", "--callers"],
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn integrated_shadowed_method_does_not_poison_field_cache() {
    let dir = tempfile::tempdir().unwrap();
    let shadow = "G.Validate(Qty, 1);";
    let real = "G.ModifyAll(Qty, 2);";
    for (first, second, line) in [(shadow, real, 5), (real, shadow, 4)] {
        let source = format!("table 50100 Goods {{ fields {{ field(1; Qty; Integer) {{}} }} procedure Validate(N: Integer; V: Integer) begin end; }}
codeunit 50101 Writer {{
procedure Save(G: Record Goods; Qty: Integer) begin
{first}
{second}
end;
procedure Go(G: Record Goods) begin Save(G, 5); end;
}}");
        std::fs::write(dir.path().join("Writer.al"), source).unwrap();
        let g = integrated_graph(dir.path(), "Writer.al", line);
        assert_eq!(g["sites"].as_array().unwrap().len(), 2, "{g}");
        assert_eq!(g["sites"][1]["kind"], "modifyAll");
        assert_eq!(g["callers"].as_array().unwrap().len(), 1);
    }
}

#[test]
fn integrated_record_qualification_survives_field_lookup() {
    let dir = tempfile::tempdir().unwrap();
    for (file, source) in [
        (
            "Qualified.al",
            "namespace Beta; table 50100 Goods { fields { field(1; Qty; Integer) {} } }",
        ),
        (
            "Quoted.al",
            r#"namespace Alpha; table 50101 "Beta.Goods" { fields { field(1; Qty; Integer) {} } }"#,
        ),
        (
            "Writer.al",
            r#"namespace App; using Alpha;
codeunit 50102 Writer {
procedure SaveQualified(A: Record Beta.Goods) begin
A.Qty := 1;
A.Validate(Qty, 1);
end;
procedure SaveQuoted(B: Record "Beta.Goods") begin
B.Qty := 2;
B.Validate(Qty, 2);
end;
procedure Go(A: Record Beta.Goods; B: Record "Beta.Goods") begin SaveQualified(A); SaveQuoted(B); end;
}"#,
        ),
    ] {
        std::fs::write(dir.path().join(file), source).unwrap();
    }
    for (line, table, writer) in [
        (4, "Goods", "SaveQualified"),
        (8, "Beta.Goods", "SaveQuoted"),
    ] {
        let g = integrated_graph(dir.path(), "Writer.al", line);
        assert_eq!(g["table"], table, "{g}");
        assert_eq!(g, integrated_graph(dir.path(), "Writer.al", line + 1));
        assert_eq!(g["sites"].as_array().unwrap().len(), 3);
        assert_eq!(g["callers"].as_array().unwrap().len(), 1);
        assert_eq!(g["callers"][0]["writer"]["procedure"], writer);
    }
}

#[test]
fn integrated_ambiguous_factory_never_selects_by_path() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Writer.al"),
        "table 50100 Goods { fields { field(1; Qty; Integer) {} } }
table 50101 Other { fields { field(1; Qty; Integer) {} } }
codeunit 50102 Writer { procedure Save(F: Codeunit Factory) begin
F.Pick().Validate(Qty, 1);
F.Pick().Qty := 2;
end; }",
    )
    .unwrap();
    for (a, b) in [("Goods", "Other"), ("Other", "Goods")] {
        for (id, table) in [(50103, a), (50104, b)] {
            std::fs::write(
                dir.path().join(format!("{id}.al")),
                format!("codeunit {id} Factory {{ procedure Pick(): Record {table} begin end; }}"),
            )
            .unwrap();
        }
        for line in [4, 5] {
            let g = integrated_graph(dir.path(), "Writer.al", line);
            assert!(g.get("error").is_some(), "{g}");
        }
        for line in [1, 2] {
            let g = integrated_graph(dir.path(), "Writer.al", line);
            assert_eq!(g["sites"].as_array().unwrap().len(), 1, "{g}");
        }
    }
}

#[test]
fn r2_factory_returns_and_page_tables_preserve_qualification() {
    for (ty, expected) in [("Beta.Goods", "Goods"), (r#""Beta.Goods""#, "Beta.Goods")] {
        for page in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            for (file, source) in [
                (
                    "Qualified.al",
                    "namespace Beta; table 50100 Goods { fields { field(1; Qty; Integer) {} } }",
                ),
                (
                    "Quoted.al",
                    r#"namespace Alpha; table 50101 "Beta.Goods" { fields { field(1; Qty; Integer) {} } }"#,
                ),
            ] {
                std::fs::write(dir.path().join(file), source).unwrap();
            }
            let (owner, receiver) = if page {
                (
                    format!("page 50102 Card {{ SourceTable = {ty}; procedure Save()"),
                    "Rec",
                )
            } else {
                (
                    format!(
                        "codeunit 50103 Factory {{ procedure Pick(): Record {ty} begin end; }} codeunit 50102 Writer {{ procedure Save(F: Codeunit Factory)"
                    ),
                    "F.Pick()",
                )
            };
            std::fs::write(dir.path().join("Writer.al"), format!("namespace App; using Alpha; {owner} begin\n{receiver}.Qty := 1;\n{receiver}.Validate(Qty, 2);\nend; }}")).unwrap();
            for line in [2, 3] {
                let g = integrated_graph(dir.path(), "Writer.al", line);
                assert_eq!(g["table"], expected, "{g}");
            }
        }
    }
}

#[test]
fn r2_implicit_factory_requires_a_unique_source() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Writer.al"),
        "table 50100 Goods { fields { field(1; Qty; Integer) {} } }
table 50101 Other { fields { field(1; Qty; Integer) {} } }
codeunit 50102 Writer { procedure Save(F: Codeunit Factory) begin
F.Pick.Validate(Qty, 1);
F.Pick.Qty := 2;
end; }",
    )
    .unwrap();
    for (id, table) in [(50103, "Goods"), (50104, "Other")] {
        std::fs::write(
            dir.path().join(format!("{id}.al")),
            format!("codeunit {id} Factory {{ procedure Pick(): Record {table} begin end; }}"),
        )
        .unwrap();
        for line in [4, 5] {
            let g = integrated_graph(dir.path(), "Writer.al", line);
            if id == 50103 {
                assert_eq!(g["table"], "Goods", "{g}");
            } else {
                assert!(g.get("error").is_some(), "{g}");
            }
        }
    }
}

#[test]
fn r2_only_accessible_matching_record_methods_shadow_writes() {
    let dir = tempfile::tempdir().unwrap();
    for (methods, write) in [
        (
            "procedure Validate(N: Integer; V: Integer) begin end; procedure Validate(N: Text; V: Text) begin end;",
            false,
        ),
        ("procedure Validate(N: Integer) begin end;", true),
        (
            "procedure Validate(N: Integer; V: Integer; Extra: Boolean := false) begin end;",
            false,
        ),
        (
            "local procedure Validate(N: Integer; V: Integer) begin end;",
            true,
        ),
        (
            "procedure Validate(N: Integer; V: Integer) begin end;",
            false,
        ),
    ] {
        std::fs::write(
            dir.path().join("Writer.al"),
            format!(
                "table 50100 Goods {{ fields {{ field(1; Qty; Integer) {{}} }} {methods} }}
codeunit 50101 Writer {{ procedure Save(G: Record Goods; Qty: Integer) begin
G.Validate(Qty, 1);
end; procedure Go(G: Record Goods) begin Save(G, 2); end; }}"
            ),
        )
        .unwrap();
        let g = integrated_graph(dir.path(), "Writer.al", 1);
        assert_eq!(
            g["sites"].as_array().unwrap().len(),
            1 + usize::from(write),
            "{methods}: {g}"
        );
        assert_eq!(g["callers"].as_array().unwrap().len(), usize::from(write));
        assert_eq!(
            integrated_graph(dir.path(), "Writer.al", 3)
                .get("error")
                .is_none(),
            write
        );
    }
}

mod dependency {
    use super::*;

    const LOCAL: &str = r#"codeunit 50100 Client {
    procedure Inspect(L: Record Books.Ledger)
    begin
        L."Net Amount" := 7;
    end;
}"#;
    const SOURCES: &[(&str, &str)] = &[
        (
            "Ledger.al",
            r#"namespace Books;
table 70000 Ledger {
    fields {
        field(1; "Net Amount"; Integer) {}
    }
}"#,
        ),
        (
            "Other.al",
            r#"namespace Books;
table 70001 Other { fields { field(1; "Net Amount"; Integer) {} } }"#,
        ),
        (
            "Writer.al",
            r#"namespace Books;
codeunit 70002 Writer {
    procedure Save(L: Record Ledger)
    var
        O: Record Other;
        N: Integer;
    begin
        L."Net Amount" := 1;
        O."Net Amount" := 2;
        L.Validate("Net Amount", 3);
        N := L."Net Amount";
        L.ModifyAll("Net Amount", 4);
    end;
    procedure Save() begin end;
}"#,
        ),
        (
            "Caller.al",
            r#"namespace Books;
codeunit 70003 Driver {
    procedure Go(W: Codeunit Writer; L: Record Ledger)
    begin
        W.Save();
        W.Save(L);
    end;
}"#,
        ),
    ];

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join(".alpackages")).unwrap();
        std::fs::write(root.join("app.json"), r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Client","publisher":"Test","version":"1.0.0.0","dependencies":[{"id":"00000000-0000-0000-0000-000000000002","name":"Journey Tools","publisher":"Test","version":"1.0.0.0"}]}"#).unwrap();
        std::fs::write(root.join("Client.al"), LOCAL).unwrap();
        dir
    }

    const TOOLS_ID: &str = "00000000-0000-0000-0000-000000000002";

    fn install(root: &Path, version: &str, count: usize) {
        install_with_id(root, TOOLS_ID, version, count);
    }

    fn install_with_id(root: &Path, id: &str, version: &str, count: usize) {
        let manifest = format!(
            r#"<Package><App Id="{id}" Name="Journey Tools" Publisher="Test" Version="{version}" /></Package>"#
        );
        let symbols = r#"{"Tables":[{"Id":70000,"Name":"Ledger"},{"Id":70001,"Name":"Other"}],"Codeunits":[{"Id":70002,"Name":"Writer"},{"Id":70003,"Name":"Driver"}]}"#;
        let mut entries = vec![
            ("NavxManifest.xml".to_owned(), manifest.into_bytes()),
            (
                "SymbolReference.json".to_owned(),
                symbols.as_bytes().to_vec(),
            ),
        ];
        for (name, text) in SOURCES.iter().take(count) {
            entries.push((format!("src/{name}"), text.as_bytes().to_vec()));
        }
        let bytes = al_emit::write_app_package(&entries, [1; 16]).unwrap();
        std::fs::write(root.join(format!(".alpackages/tools-{version}.app")), bytes).unwrap();
    }

    // Reproduce with al-explorer field-journey Client.al 4 13 --include-package "Journey Tools" --callers --json
    #[test]
    fn package_field_from_workspace_use_filters_receivers_and_overloads() {
        let dir = fixture();
        let root = dir.path();
        install(root, "2.3.4.5", SOURCES.len());
        let args = ["Client.al", "4", "13"];
        assert!(!journey_in(root, &args, &["--json"]).status.success());
        let out = journey_in(
            root,
            &args,
            &["--include-package", "Journey Tools", "--callers", "--json"],
        );
        assert!(out.status.success(), "{out:?}");
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["package"]["version"], "2.3.4.5");
        assert_eq!(report["package"]["origin"], "embeddedSource");
        assert_eq!(report["field"], "Net Amount");
        let sites = report["sites"].as_array().unwrap();
        assert_eq!(sites.len(), 6, "{report}");
        let writer: Vec<_> = sites
            .iter()
            .filter(|s| s["object"] == "codeunit Writer")
            .map(|s| (s["line"].as_u64().unwrap(), s["kind"].as_str().unwrap()))
            .collect();
        assert_eq!(
            writer,
            [
                (8, "assignment"),
                (10, "validate"),
                (11, "read"),
                (12, "modifyAll")
            ]
        );
        assert_eq!(report["callers"].as_array().unwrap().len(), 1, "{report}");
        assert_eq!(report["callers"][0]["line"], 6);
        assert!(!report.to_string().contains(".alpackages"));
        assert!(!report.to_string().contains("N := L"));
    }

    #[test]
    fn qualified_use_excludes_a_same_named_workspace_table() {
        let dir = fixture();
        let root = dir.path();
        install(root, "1.0.0.0", SOURCES.len());
        std::fs::write(
            root.join("Mirror.al"),
            SOURCES[0]
                .1
                .replace("Books", "Mirror")
                .replace("70000", "50102"),
        )
        .unwrap();
        let args = ["Client.al", "4", "13", "Mirror.al"];
        let out = journey_in(
            root,
            &args,
            &["--include-package", "Journey Tools", "--json"],
        );
        assert!(out.status.success(), "{out:?}");
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["sites"].as_array().unwrap().len(), 6, "{report}");
        assert!(!report.to_string().contains("Mirror.al"));
        assert!(report.get("callers").is_none());
    }

    #[test]
    fn package_base_can_supply_an_extension_target_without_the_field() {
        let dir = fixture();
        let root = dir.path();
        install(root, "1.0.0.0", SOURCES.len());
        std::fs::write(
            root.join("Ext.al"),
            r#"tableextension 50101 Extra extends Books.Ledger {
    fields { field(50101; "Local Qty"; Integer) {} }
}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("Client.al"),
            LOCAL.replace("Net Amount", "Local Qty"),
        )
        .unwrap();
        let out = journey_in(
            root,
            &["Ext.al", "2", "29", "Client.al"],
            &["--include-package", "Journey Tools", "--json"],
        );
        assert!(out.status.success(), "{out:?}");
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["sites"].as_array().unwrap().len(), 2, "{report}");
    }

    #[test]
    fn dependency_scope_counts_only_eligible_versions() {
        let dir = fixture();
        let root = dir.path();
        install_with_id(
            root,
            "00000000-0000-0000-0000-000000000003",
            "99.0.0.0",
            SOURCES.len(),
        );
        install(root, "0.9.0.0", SOURCES.len());
        install(root, "1.2.0.0", SOURCES.len());

        let project = al_project::project::find_project(root).unwrap();
        assert_eq!(
            project.packages,
            [root.join(".alpackages/tools-1.2.0.0.app")]
        );
        let out = journey_in(
            root,
            &["Client.al", "4", "13"],
            &["--include-package", "Journey Tools", "--json"],
        );
        assert!(out.status.success(), "{out:?}");
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["package"]["app_id"], TOOLS_ID);
        assert_eq!(report["package"]["version"], "1.2.0.0");
    }

    #[test]
    fn dependency_scope_fails_closed() {
        let dir = fixture();
        let root = dir.path();
        let run = || {
            journey_in(
                root,
                &["Client.al", "4", "13"],
                &["--include-package", "Journey Tools", "--json"],
            )
        };
        for (count, expected) in [
            (0, "complete embedded"),
            (1, "complete embedded"),
            (SOURCES.len(), "Multiple dependency"),
        ] {
            install(root, "1.0.0.0", count);
            if count == SOURCES.len() {
                install(root, "2.0.0.0", count);
            }
            let out = run();
            assert!(!out.status.success());
            assert!(
                String::from_utf8_lossy(&out.stdout).contains(expected),
                "{out:?}"
            );
        }
        for flags in [
            &["--include-package", "Journey Tools", "--html"][..],
            &["--include-package", "A", "--include-package", "B"],
        ] {
            assert!(
                !journey_in(root, &["Client.al", "4", "13"], flags)
                    .status
                    .success()
            );
        }
    }
}
