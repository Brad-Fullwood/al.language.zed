//! Exercise the installed task arguments against real projects and inspect
//! results, exit status and files. The extension smoke checks cover parsing.

use super::run_al_in;
use serde_json::Value;
use std::path::Path;
use std::process::Output;

fn project() -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("AL project ")
        .tempdir()
        .unwrap();
    init_project(dir.path());
    dir
}

fn init_project(root: &Path) {
    std::fs::write(
        root.join("app.json"),
        r#"{"id":"89bfe569-d1d2-4d4d-a42b-fd82efab5501","name":"Task Example",
            "publisher":"Test","version":"1.0.0.0","runtime":"15.0",
            "features":["TranslationFile"],"idRanges":[{"from":50100,"to":50199}]}"#,
    )
    .unwrap();
    al_test_harness::track_project_daemon(root);
}

fn task_definition(label: &str) -> Value {
    let tasks: Vec<Value> =
        serde_json::from_str(include_str!("../../../../languages/al/tasks.json")).unwrap();
    let task = tasks.iter().find(|t| t["label"] == label).unwrap();
    assert_eq!(task["command"], "al-explorer");
    task.clone()
}

fn task(label: &str) -> Vec<String> {
    task_definition(label)["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap().to_owned())
        .collect()
}

fn json_output(root: &Path, args: &[&str], expected: i32) -> Value {
    let result = run_al_in(root, &[args, &["--json"]].concat());
    assert_eq!(result.status.code(), Some(expected), "{args:?}: {result:?}");
    serde_json::from_slice(&result.stdout)
        .unwrap_or_else(|error| panic!("{args:?}: {error}: {result:?}"))
}

fn run_task(root: &Path, label: &str, vars: &[(&str, &str)]) -> Output {
    let args = task(label)
        .into_iter()
        .map(|arg| {
            vars.iter()
                .fold(arg, |arg, (var, value)| arg.replace(var, value))
        })
        .collect::<Vec<_>>();
    let definition = task_definition(label);
    let env: Vec<_> = definition["env"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, var)| {
            let (_, value) = vars
                .iter()
                .find(|(name, _)| Some(*name) == var.as_str())
                .unwrap();
            (key.as_str(), *value)
        })
        .collect();
    super::run_al_with_env(
        root,
        &args.iter().map(String::as_str).collect::<Vec<_>>(),
        None,
        &env,
    )
}

const TESTS: &str = r#"codeunit 50100 "Task Tests"
{
    Subtype = Test;

    [Test]
    procedure "Posts Order"()
    begin
        if 1 + 1 <> 2 then
            Error('Arithmetic');
    end;

    [Test]
    procedure Fails()
    begin
        Error('Selected failure');
    end;

}
"#;

const LIVE_ONLY: &str = r#"codeunit 50109 "Live Tests"
{
    Subtype = Test;
    [Test]
    procedure NeedsServer()
    begin
        Page.Run(Page::"Customer List");
    end;
}
"#;

#[test]
fn inline_method_requires_an_explicit_unambiguous_selection() {
    let dir = project();
    let root = dir.path();
    std::fs::write(root.join("Task Tests.al"), TESTS).unwrap();
    let env = [("AL_ZED_TEST_METHOD", "Fails")];
    let plain = ["test-run", "50100", "--method", "Posts Order"];
    let run = super::run_al_with_env(root, &plain, None, &env);
    assert!(run.status.success(), "{run:?}");
    let both = super::run_al_with_env(root, &[&plain[..], &["--zed-method"]].concat(), None, &env);
    assert_eq!(both.status.code(), Some(2), "{both:?}");
    let empty = super::run_al_with_env(
        root,
        &["test-run", "50100", "--zed-method"],
        None,
        &[("AL_ZED_TEST_METHOD", "")],
    );
    assert!(!empty.status.success(), "{empty:?}");
    assert!(
        String::from_utf8_lossy(&empty.stderr).contains("AL_ZED_TEST_METHOD"),
        "{empty:?}"
    );
}

#[test]
fn inline_task_runs_only_the_quoted_method_and_history_finds_it() {
    let dir = project();
    let root = dir.path();
    std::fs::write(root.join("Task Tests.al"), TESTS).unwrap();
    let output = run_task(
        root,
        "AL: Run Test $ZED_CUSTOM_method",
        &[
            ("$ZED_CUSTOM_codeunit", "50100"),
            ("$ZED_CUSTOM_method", r#""Posts Order""#),
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("1/1 passed") && text.contains("Posts Order"),
        "{text}"
    );
    assert!(
        !text.contains("Fails") && !text.contains("NeedsServer"),
        "{text}"
    );
    for method in ["Posts Order", r#""Posts Order""#] {
        let answer = json_output(
            root,
            &["test-results", "--codeunit", "50100", "--method", method],
            0,
        );
        assert!(!answer["lastResult"].is_null(), "{method}: {answer}");
    }
}

#[test]
fn run_all_explains_failures_skips_and_empty_selections() {
    let dir = project();
    let root = dir.path();
    std::fs::write(root.join("Task Tests.al"), TESTS).unwrap();
    std::fs::write(root.join("Live Tests.al"), LIVE_ONLY).unwrap();
    let all = run_task(root, "AL: Run All Tests", &[]);
    assert_eq!(all.status.code(), Some(1), "{all:?}");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&all.stdout),
        String::from_utf8_lossy(&all.stderr)
    );
    assert!(
        text.contains("Fails") && text.contains("Selected failure"),
        "{text}"
    );
    let missing = json_output(root, &["test-run-all", "--filter", "Missing*"], 1);
    assert!(
        missing["error"].as_str().unwrap().contains("Missing*"),
        "{missing}"
    );
    let skipped = json_output(root, &["test-run-all", "--filter", "NeedsServer"], 4);
    assert_eq!(skipped["noTestRan"], true, "{skipped}");
    assert!(
        skipped["noTestRanReason"]
            .as_str()
            .unwrap()
            .contains("--live"),
        "{skipped}"
    );
    let passed = json_output(root, &["test-run-all", "--filter", "Posts*"], 0);
    assert_eq!(passed["totals"]["passed"], 1, "{passed}");
}

const TABLE: &str = r#"table 50110 "Interesting Table"
{
    Caption = 'Order caption';
    fields
    {
        field(1; "Entry No."; Integer) { Caption = 'Order number'; }
    }
    keys
    {
        key(PK; "Entry No.") { Clustered = true; }
    }
}
"#;

#[test]
fn xlf_generation_writes_the_selected_app_from_a_parent_or_source_directory() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().join("Sales App");
    let src = root.join("Source Files");
    std::fs::create_dir_all(&src).unwrap();
    init_project(&root);
    al_test_harness::track_project_daemon(&src);
    std::fs::write(src.join("Order Table.al"), TABLE).unwrap();
    let result = json_output(
        folder.path(),
        &["xlf", "generate", "--project", "Sales App"],
        0,
    );
    let file = Path::new(result["path"].as_str().unwrap());
    // Windows can return a verbatim path, and macOS temp paths can use
    // a symlink. Compare the actual output file, including its name.
    let expected = root.join("Translations").join("Task Example.g.xlf");
    assert_eq!(
        file.canonicalize().unwrap(),
        expected.canonicalize().unwrap(),
        "{result}"
    );
    assert_eq!(result["units"], 2, "{result}");
    assert!(std::fs::read_to_string(file)
        .unwrap()
        .contains("Order caption"));

    // A second run must actually update the same file.
    std::fs::write(
        src.join("Order Table.al"),
        TABLE.replace("Order caption", "Updated caption"),
    )
    .unwrap();
    let task = run_task(&src, "AL: XLIFF Generate Translation File", &[]);
    assert!(task.status.success(), "{task:?}");
    assert!(std::fs::read_to_string(file)
        .unwrap()
        .contains("Updated caption"));
    assert!(!src.join("Translations").exists());
    assert!(!folder.path().join("Translations").exists());
}

#[test]
fn multi_file_lint_emits_one_result_with_each_file_and_error() {
    let dir = project();
    let root = dir.path();
    let first = "First unit.al";
    let second = "Second.al";
    std::fs::write(root.join(first), r#"codeunit 50101 "First unit" {}"#).unwrap();
    std::fs::write(root.join(second), "codeunit 50102 Second {}").unwrap();
    // An unrelated file with the joined name must not displace two real inputs.
    std::fs::write(
        root.join(format!("{first} {second}")),
        "codeunit 50103 Other {}",
    )
    .unwrap();
    let mut expected = Vec::new();
    for file in [first, second] {
        let result = run_al_in(root, &["lint", file, "--json"]);
        let diagnostics: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert!(diagnostics.is_array(), "{result:?}");
        expected.push(serde_json::json!({"file": file, "diagnostics": diagnostics}));
    }
    let code = i32::from(
        expected
            .iter()
            .any(|row| !row["diagnostics"].as_array().unwrap().is_empty()),
    );
    let answer = json_output(root, &["lint", first, second], code);
    assert_eq!(answer, Value::Array(expected.clone()));
    let invalid = json_output(root, &["lint", "Missing.al", first], 1);
    assert_eq!(invalid[0]["file"], "Missing.al");
    assert!(invalid[0]["error"].as_str().unwrap().contains("Missing.al"));
    assert_eq!(invalid[1], expected[0]);
    let split = json_output(
        root,
        &["lint", "First", "unit.al"],
        i32::from(!expected[0]["diagnostics"].as_array().unwrap().is_empty()),
    );
    assert_eq!(split, expected[0]["diagnostics"]);
}

#[test]
fn paging_or_selecting_fields_cannot_turn_findings_into_a_pass() {
    let dir = project();
    let root = dir.path();
    std::fs::write(root.join("Order Table.al"), TABLE).unwrap();
    std::fs::write(
        root.join("SQL.al"),
        r#"codeunit 50101 "Order Report"
{
    procedure ShowOrders()
    var
        Orders: Record "Interesting Table";
    begin
        if Orders.FindSet() then
            repeat
                Message('Order');
            until Orders.Next() = 0;
    end;
}
"#,
    )
    .unwrap();
    for (command, field) in [("sql-scan", "kind"), ("audit-data", "field")] {
        let findings = json_output(root, &[command], 1);
        assert!(!findings.as_array().unwrap().is_empty(), "{findings}");
        let narrowed = json_output(root, &[command, "--fields", field], 1);
        let row = &narrowed["items"][0];
        assert_eq!(row.as_object().unwrap().len(), 1, "{narrowed}");
        assert_eq!(row[field], findings[0][field]);
        let page = json_output(root, &[command, "--offset", "1000", "--limit", "1"], 1);
        assert_eq!(page["items"], serde_json::json!([]));
        assert_eq!(page["total"], findings.as_array().unwrap().len());
        let output = run_al_in(root, &[command, "--limit", "0"]);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.code(), Some(1), "{text}");
        assert!(
            !text.contains("No SQL")
                && !text.contains("No table fields")
                && !text.contains("1 to 0"),
            "{text}"
        );
    }
}

#[test]
fn workspace_fixups_touch_only_missing_properties_and_survive_a_second_run() {
    let dir = project();
    let root = dir.path();
    let src = root.join("Source Files");
    std::fs::create_dir(&src).unwrap();
    let table = root.join("Order Table.al");
    let page = src.join("Order Card.al");
    std::fs::write(&table, TABLE).unwrap();
    std::fs::write(
        &page,
        r#"page 50111 "Order Card"
{
    PageType = Card;
    SourceTable = "Interesting Table";
    layout
    {
        area(Content)
        {
            field(EntryNo; Rec."Entry No.") { }
            field(Existing; Rec."Entry No.") { ApplicationArea = Basic; }
        }
    }
}
"#,
    )
    .unwrap();
    let before = run_task(root, "AL: Audit DataClassification", &[]);
    assert_eq!(before.status.code(), Some(1), "{before:?}");
    for (label, file, inserted) in [
        (
            "AL: Add ApplicationArea (workspace fixup)",
            &page,
            "ApplicationArea = All;",
        ),
        (
            "AL: Add DataClassification (workspace fixup)",
            &table,
            "DataClassification = CustomerContent;",
        ),
    ] {
        let applied = run_task(&src, label, &[]);
        assert!(applied.status.success(), "{applied:?}");
        let first = std::fs::read_to_string(file).unwrap();
        assert_eq!(first.matches(inserted).count(), 1, "{first}");
        let repeated = run_task(&src, label, &[]);
        assert!(repeated.status.success(), "{repeated:?}");
        assert_eq!(std::fs::read_to_string(file).unwrap(), first);
    }
    let page = std::fs::read_to_string(page).unwrap();
    assert!(
        page.contains("ApplicationArea = Basic;") && !page.contains("DataClassification"),
        "{page}"
    );
    let table = std::fs::read_to_string(table).unwrap();
    assert!(
        table.contains("Order number") && !table.contains("ApplicationArea"),
        "{table}"
    );
    let after = json_output(
        root,
        &["audit-data", "--fields", "field", "--limit", "0"],
        0,
    );
    assert_eq!(after["total"], 1, "{after}");
    assert_eq!(after["items"], serde_json::json!([]), "{after}");
}

#[test]
fn format_all_from_a_source_directory_covers_the_app_and_skips_links() {
    let dir = project();
    let root = dir.path();
    let src = root.join("Source Files");
    std::fs::create_dir(&src).unwrap();
    al_test_harness::track_project_daemon(&src);
    let mut files = Vec::new();
    for (id, parent) in [(50102, root), (50103, src.as_path())] {
        let path = parent.join(format!("Unit {id}.al"));
        let source = format!(
            "codeunit {id} Unit{id}\n{{\nprocedure DoWork()\nbegin\nMessage('test');\nend;\n}}\n"
        );
        std::fs::write(&path, &source).unwrap();
        files.push((path, source));
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&src, root.join("Source alias")).unwrap();
        std::os::unix::fs::symlink(&files[0].0, src.join("Alias.al")).unwrap();
        std::os::unix::fs::symlink(root.join("Missing.al"), src.join("Dangling.al")).unwrap();
    }
    let check = json_output(&src, &["format", "--all", "--check"], 1);
    assert_eq!(check["total"], 2, "{check}");
    assert_eq!(check["changed"], 2, "{check}");
    for (path, source) in &files {
        assert_eq!(std::fs::read_to_string(path).unwrap(), *source);
    }
    let output = run_task(&src, "AL: Format All", &[]);
    assert!(output.status.success(), "{output:?}");
    for (path, source) in &files {
        assert_ne!(std::fs::read_to_string(path).unwrap(), *source);
    }
    let check = json_output(&src, &["format", "--all", "--check"], 0);
    assert_eq!(check["total"], 2, "{check}");
    assert_eq!(check["changed"], 0, "{check}");
}

#[test]
fn debug_scaffolding_targets_the_app_and_refuses_a_directory_as_a_config() {
    let dir = project();
    let root = dir.path();
    let src = root.join("Source Files");
    std::fs::create_dir(&src).unwrap();
    let path = root.join(".zed/debug.json");
    let output = run_task(&src, "AL: Generate Debug Config (.zed/debug.json)", &[]);
    assert!(output.status.success(), "{output:?}");
    assert!(path.is_file(), "{output:?}");
    assert!(!src.join(".zed").exists());
    let configs: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(configs
        .as_array()
        .unwrap()
        .iter()
        .any(|config| config["adapter"] == "al"));

    std::fs::write(&path, "[ /* my changes */ ]").unwrap();
    let exists = json_output(&src, &["init-debug"], 0);
    assert_eq!(exists["status"], "exists", "{exists}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "[ /* my changes */ ]"
    );

    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let error = json_output(root, &["init-debug"], 1);
    assert!(
        error["error"].as_str().unwrap().contains("debug.json"),
        "{error}"
    );
    assert!(path.is_dir());
}

#[test]
fn snapshot_record_fields_filter_text_without_enabling_global_json_projection() {
    let dir = project();
    let root = &dir.path().join("Snapshot Captures");
    std::fs::create_dir(root).unwrap();
    let zip = "Order snapshot.zip";
    std::fs::write(
        root.join(zip),
        al_bc::snapshot::archive::test_support::synthetic_zip(),
    )
    .unwrap();
    let mut args = [
        "snapshot",
        "show",
        zip,
        "--vars",
        "Rec",
        "--fields",
        "Name,Amount",
        "--stop",
        "1",
    ];
    let output = run_al_in(root, &args);
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("Name = 'Stark'") && text.contains("Amount = 12.5"),
        "{text}"
    );
    // A record always retains its primary key and current filters.
    assert!(
        text.contains("No. = 'SO1'") && !text.contains("Error capture 2"),
        "{text}"
    );
    args[6] = "Name";
    let selected = run_al_in(root, &args);
    assert!(selected.status.success(), "{selected:?}");
    let text = String::from_utf8(selected.stdout).unwrap();
    assert!(
        text.contains("Name = 'Stark'") && !text.contains("Amount = 12.5"),
        "{text}"
    );
    let json = json_output(root, &args, 0);
    assert_eq!(json["stops"].as_array().unwrap().len(), 1, "{json}");
    assert!(json["stops"][0].to_string().contains("12.5"), "{json}");
}

#[test]
fn creating_an_app_twice_preserves_the_users_manifest() {
    let dir = tempfile::Builder::new()
        .prefix("New AL App ")
        .tempdir()
        .unwrap();
    let root = dir.path();
    let created = run_task(root, "AL: New Project", &[]);
    assert!(created.status.success(), "{created:?}");
    let path = root.join("app.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(
        manifest["id"].as_str().is_some_and(|id| !id.is_empty()),
        "{manifest}"
    );
    assert!(root.join(".zed/debug.json").is_file());
    manifest["name"] = "Keep this name".into();
    std::fs::write(&path, manifest.to_string()).unwrap();
    let refused = run_task(root, "AL: New Project", &[]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("already contains an AL project"),
        "{refused:?}"
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), manifest.to_string());
}

#[test]
fn compile_and_package_export_the_current_app_from_a_source_directory() {
    let dir = project();
    let root = dir.path();
    let src = root.join("Source Files");
    std::fs::create_dir(&src).unwrap();
    std::fs::create_dir(root.join(".zed")).unwrap();
    std::fs::write(
        root.join(".zed/settings.json"),
        r#"{"al.useOfficialCompiler":false}"#,
    )
    .unwrap();
    let source = src.join("Order Logic.al");
    let artifact = root.join("Test_Task Example_1.0.0.0.app");
    for (label, name) in [
        ("AL: Compile", "First Build"),
        ("AL: Package (.app)", "Updated Build"),
    ] {
        std::fs::write(&source, format!(r#"codeunit 50101 "{name}" {{}}"#)).unwrap();
        let output = run_task(&src, label, &[]);
        assert!(output.status.success(), "{label}: {output:?}");
        assert_eq!(super::exported_codeunits(&artifact), [name]);
    }
    let permissions = run_task(&src, "AL: Generate Permission Set", &[]);
    assert!(permissions.status.success(), "{permissions:?}");
    let text = String::from_utf8(permissions.stdout).unwrap();
    assert!(text.contains(r#"codeunit "Updated Build" = X"#), "{text}");
    assert!(!text.contains("First Build"), "{text}");
    std::fs::write(source, "codeunit 50101 Broken {").unwrap();
    let invalid = run_task(&src, "AL: Package (.app)", &[]);
    assert_eq!(invalid.status.code(), Some(1), "{invalid:?}");
    assert!(!String::from_utf8_lossy(&invalid.stdout).contains("succeeded"));
}

#[test]
fn organize_tasks_preview_then_rename_without_changing_source() {
    let dir = project();
    let root = dir.path();
    let before = root.join("Old name.al");
    std::fs::write(&before, TABLE).unwrap();
    let preview = run_task(root, "AL: Organize File Names (Preview)", &[]);
    assert!(preview.status.success(), "{preview:?}");
    assert_eq!(std::fs::read_to_string(&before).unwrap(), TABLE);
    let rename = run_task(root, "AL: Organize File Names (Apply)", &[]);
    assert!(rename.status.success(), "{rename:?}");
    assert!(!before.exists(), "{rename:?}");
    let after = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "al"))
        .unwrap();
    assert_eq!(std::fs::read_to_string(&after).unwrap(), TABLE);
    for output in [preview, rename] {
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(
            text.contains("Old name.al")
                && text.contains(after.file_name().unwrap().to_str().unwrap()),
            "{text}"
        );
    }
}

#[test]
fn project_writes_do_not_guess_between_sibling_apps() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path();
    for name in ["Sales", "Purchasing"] {
        let app = parent.join(name);
        std::fs::create_dir(&app).unwrap();
        init_project(&app);
        std::fs::write(app.join("Orders.al"), TABLE).unwrap();
    }
    al_test_harness::track_project_daemon(parent);
    for args in [
        &["xlf", "generate"][..],
        &["format", "--all"],
        &["init-debug"],
    ] {
        let error = json_output(parent, args, 1);
        assert!(
            error["error"]
                .as_str()
                .unwrap()
                .contains("Multiple AL projects"),
            "{error}"
        );
    }
    for name in ["Sales", "Purchasing"] {
        let app = parent.join(name);
        assert_eq!(
            std::fs::read_to_string(app.join("Orders.al")).unwrap(),
            TABLE
        );
        assert!(!app.join("Translations").exists());
        assert!(!app.join(".zed").exists());
    }
    assert!(!parent.join(".zed").exists());
}

#[test]
fn per_test_timeout_does_not_time_out_project_loading_or_selection() {
    let dir = project();
    let root = dir.path();
    std::fs::write(root.join("Task Tests.al"), TESTS).unwrap();
    // No selected test can exceed this timeout. Project loading and the
    // daemon handshake have their own budget.
    let result = json_output(
        root,
        &["test-run-all", "--timeout-ms", "1", "--filter", "Missing*"],
        1,
    );
    assert!(
        result["error"].as_str().unwrap().contains("Missing*"),
        "{result}"
    );
}

#[cfg(unix)]
#[test]
fn shell_expansion_preserves_a_quoted_method_and_reports_missing_tools() {
    use std::process::{Command, Stdio};
    let dir = project();
    let root = dir.path();
    let home = tempfile::tempdir().unwrap();
    let bin = al_test_harness::al_explorer_binary();
    let names = [
        "--live",
        "-x",
        "O'Brien, café! (2)",
        "Cost $HOME",
        "One; Two",
        "Pay `>marker`",
        "$(>marker)",
        "  spaced  ",
        r#"A "B" C"#,
        r#"A ""B"" C"#,
        r#"ends with ""#,
        "ราคาที่ดี",
    ];
    let mut source = TESTS.trim_end().strip_suffix('}').unwrap().to_owned();
    for name in names {
        let escaped = name.replace('"', "\"\"");
        source.push_str(&format!(
            "    [Test]\n    procedure \"{escaped}\"()\n    begin\n    end;\n"
        ));
    }
    source.push('}');
    std::fs::write(root.join("Task Tests.al"), source).unwrap();
    let shell_task = |label, method: &str| {
        // Like Zed, give the shell one command line assembled from the
        // template and the runnable's source-spelled captures.
        let args = task(label)
            .join(" ")
            .replace("$ZED_CUSTOM_codeunit", "50100")
            .replace("$ZED_CUSTOM_method", method);
        let mut command = Command::new("/bin/sh");
        if let Some(env) = task_definition(label)["env"].as_object() {
            for (key, capture) in env {
                assert_eq!(capture, "$ZED_CUSTOM_method");
                command.env(key, method);
            }
        }
        command
            .args(["-c", &format!("al-explorer {args}")])
            .current_dir(root)
            .stdin(Stdio::null())
            .env("PATH", bin.parent().unwrap())
            .env("HOME", home.path())
            .env_remove("AL_TOOL_PATH")
            .env_remove("AL_DOTNET_PATH")
            .env_remove("DOTNET_ROOT")
            .output()
            .unwrap()
    };
    let run = shell_task("AL: Run Test $ZED_CUSTOM_method", r#""Posts Order""#);
    assert!(run.status.success(), "{run:?}");
    let text = String::from_utf8(run.stdout).unwrap();
    assert!(
        text.contains("Posts Order") && text.contains("1/1 passed"),
        "{text}"
    );
    assert!(!text.contains("Selected failure"), "{text}");
    for name in names {
        let capture = format!("\"{}\"", name.replace('"', "\"\""));
        let run = shell_task("AL: Run Test $ZED_CUSTOM_method", &capture);
        assert!(!root.join("marker").exists(), "{capture}");
        assert!(run.status.success(), "{capture}: {run:?}");
        let text = String::from_utf8(run.stdout).unwrap();
        assert!(
            text.contains("1/1 passed") && text.lines().any(|line| line == format!("  ✓ {name}")),
            "{capture}: {text}"
        );
    }
    let setup = shell_task("AL: Check Toolchain", "");
    assert_eq!(setup.status.code(), Some(1), "{setup:?}");
    let message = String::from_utf8(setup.stdout).unwrap();
    assert!(
        message.contains("ALTool") && message.contains("dotnet tool install"),
        "{message}"
    );
}

#[test]
fn architecture_rule_examples_reach_the_same_verdict_in_the_cli() {
    // project_schemas.cjs checks the very same inputs in the editor schema.
    let dir = project();
    let root = dir.path();
    std::fs::write(root.join("Order Table.al"), TABLE).unwrap();
    let cases: Vec<Value> = serde_json::from_str(include_str!("arch_rules.json")).unwrap();
    for case in cases {
        let rules = serde_json::json!({"rules": [case["rule"]]});
        std::fs::write(root.join(".alarch.json"), rules.to_string()).unwrap();
        let mut args = task("AL: Architecture Lint");
        args.push("--json".to_owned());
        let output = run_al_in(root, &args.iter().map(String::as_str).collect::<Vec<_>>());
        let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
        if case["valid"] == true {
            let findings = answer
                .as_array()
                .unwrap_or_else(|| panic!("{case}: {answer}"));
            assert_eq!(
                output.status.success(),
                findings.is_empty(),
                "{case}: {answer}"
            );
            if case["rule"]["id"] == "Prefix" {
                assert!(
                    findings.iter().any(|row| row["ruleId"] == "Prefix"),
                    "{answer}"
                );
            }
        } else {
            assert!(!output.status.success(), "{case}: {answer}");
            assert!(
                answer["error"]
                    .as_str()
                    .is_some_and(|error| error.contains(".alarch.json")),
                "{case}: {answer}"
            );
        }
    }
}

#[test]
fn inline_tests_and_reports_resolve_from_the_selected_source_folder() {
    let dir = project();
    let root = dir.path();
    let src = root.join("Tests and Reports");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("Test Suite.al"), TESTS).unwrap();
    al_test_harness::track_project_daemon(&src);
    let outcome = run_task(
        &src,
        "AL: Run Test $ZED_CUSTOM_method",
        &[
            ("$ZED_CUSTOM_codeunit", "50100"),
            ("$ZED_CUSTOM_method", r#""Posts Order""#),
        ],
    );
    assert!(outcome.status.success(), "{outcome:?}");
    let answer = json_output(
        &src,
        &[
            "test-run-all",
            "--filter",
            "Posts*",
            "--junit-out",
            "Selected Tests.xml",
            "--cobertura-out",
            "Selected Coverage.xml",
        ],
        0,
    );
    assert_eq!(answer["totals"]["passed"], 1, "{answer}");
    let junit = std::fs::read_to_string(src.join("Selected Tests.xml")).unwrap();
    assert!(
        junit.contains("Posts Order") && !junit.contains("Fails"),
        "{junit}"
    );
    let coverage = std::fs::read_to_string(src.join("Selected Coverage.xml")).unwrap();
    assert!(coverage.contains("<coverage"), "{coverage}");
    assert!(!root.join("Selected Tests.xml").exists());
    assert!(!root.join("Selected Coverage.xml").exists());
}

#[test]
fn discovery_routing_coverage_and_mutation_follow_the_same_selected_file() {
    let dir = project();
    let src = dir.path().join("Test Suite");
    std::fs::create_dir(&src).unwrap();
    let logic = src.join("Order Logic.al");
    let source = r#"codeunit 50105 "Order Logic"
{
    procedure Increment(Value: Integer): Integer
    begin
        exit(Value + 1);
    end;
}
"#;
    std::fs::write(&logic, source).unwrap();
    std::fs::write(
        src.join("Sample Tests.al"),
        r#"codeunit 50100 "Sample Tests"
{
    Subtype = Test;
    [Test]
    procedure TestAddition()
    var
        Logic: Codeunit "Order Logic";
    begin
        if Logic.Increment(2) <> 3 then Error('Wrong sum');
    end;
}
"#,
    )
    .unwrap();
    let inspect = |label| {
        let args = task(label);
        json_output(
            &src,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
            0,
        )
    };
    let discovered = inspect("AL: Discover Tests");
    assert_eq!(discovered[0]["id"], 50100, "{discovered}");
    assert_eq!(discovered[0]["tests"].as_array().unwrap().len(), 1);
    let routes = inspect("AL: Classify Tests (routing)");
    let route = &routes["classifications"][0];
    assert_eq!(route["methodName"], "TestAddition", "{routes}");
    assert_eq!(route["runsLocally"], true, "{routes}");
    let coverage = inspect("AL: Test Coverage Summary");
    let entry = &coverage["coverage"][0];
    assert_eq!(entry["testProcedure"], "TestAddition", "{coverage}");
    assert_eq!(entry["covers"][0]["name"], "Increment", "{coverage}");
    let affected = json_output(&src, &["test-affected", "Order Logic.al"], 0);
    assert_eq!(
        affected["affected"][0]["methodName"], "TestAddition",
        "{affected}"
    );
    let default = inspect("AL: Mutation Testing");
    let selected = json_output(&src, &["test-mutate", "--files", "Order Logic.al"], 0);
    for result in [&default, &selected] {
        let variants = result["variants"].as_array().unwrap();
        assert!(!variants.is_empty(), "{result}");
        assert_eq!(result["killed"], variants.len(), "{result}");
        for mutant in variants {
            let file = Path::new(mutant["variant"]["file"].as_str().unwrap());
            assert_eq!(file.canonicalize().unwrap(), logic.canonicalize().unwrap());
            assert_eq!(
                mutant["killingTest"]["procedure"], "TestAddition",
                "{mutant}"
            );
        }
    }
    assert_eq!(std::fs::read_to_string(logic).unwrap(), source);
}

#[test]
fn dot_graph_exports_are_plain_text_or_one_json_record_as_requested() {
    let dir = project();
    let root = dir.path();
    std::fs::write(root.join("Order Table.al"), TABLE).unwrap();
    for command in ["graph", "deps-graph"] {
        let plain = run_al_in(root, &[command, "--format", "dot"]);
        assert!(plain.status.success(), "{plain:?}");
        let dot = String::from_utf8(plain.stdout).unwrap();
        assert!(
            dot.starts_with("digraph ") && dot.trim().ends_with('}'),
            "{dot}"
        );
        let compact = run_al_in(root, &[command, "--format", "dot", "--compact"]);
        assert!(compact.status.success(), "{compact:?}");
        let text = String::from_utf8(compact.stdout).unwrap();
        assert_eq!(text.lines().count(), 1, "{command}: {text}");
        let envelope: Value = serde_json::from_str(&text).unwrap();
        assert!(
            envelope["content"]
                .as_str()
                .unwrap()
                .starts_with("digraph "),
            "{envelope}"
        );
    }
    let invalid = json_output(root, &["graph", "--format", "csv"], 2);
    assert!(
        invalid["error"].as_str().unwrap().contains("csv"),
        "{invalid}"
    );
}
