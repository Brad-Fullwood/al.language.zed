//! Black-box smoke tests for the `al-explorer` CLI against the bundled fixture.
//!
//! `al-explorer` is a thin client that auto-spawns the `al-lsp` daemon; it
//! resolves `al-lsp` first as a sibling of its own executable, so running the
//! `target/debug/al-explorer` binary finds `target/debug/al-lsp` with no PATH
//! setup. The first command pays the daemon cold-start; the rest are fast.

use std::collections::BTreeSet;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use al_test_harness::{al_explorer_binary, test_project_dir};

#[path = "support/subscribers.rs"]
mod subscribers;
#[path = "support/symbol_package.rs"]
mod symbol_package;
use symbol_package::symbol_package_with_source;

#[path = "support/fixture.rs"]
mod fixture;
use fixture::isolated_test_project;

static CAPTURE_ID: AtomicU64 = AtomicU64::new(0);

#[path = "cli_smoke/task_outcomes.rs"]
mod task_outcomes;

fn run_al_in_with_runtime(
    project: &std::path::Path,
    args: &[&str],
    runtime_root: Option<&std::path::Path>,
) -> std::process::Output {
    run_al_with_env(project, args, runtime_root, &[])
}

fn run_al_with_env(
    project: &std::path::Path,
    args: &[&str],
    runtime_root: Option<&std::path::Path>,
    env: &[(&str, &str)],
) -> std::process::Output {
    let capture_id = CAPTURE_ID.fetch_add(1, Ordering::Relaxed);
    let capture_root = std::env::temp_dir().join(format!(
        "al-explorer-smoke-{}-{capture_id}-{}",
        std::process::id(),
        args.first().copied().unwrap_or("command")
    ));
    let stdout_path = capture_root.with_extension("stdout");
    let stderr_path = capture_root.with_extension("stderr");
    let stdout = std::fs::File::create(&stdout_path).expect("create al-explorer stdout capture");
    let stderr = std::fs::File::create(&stderr_path).expect("create al-explorer stderr capture");
    let mut command = Command::new(al_explorer_binary());
    command
        .args(args)
        .envs(env.iter().copied())
        .current_dir(project)
        // A Windows daemon descendant can inherit a capture pipe handle even
        // though its standard stream is redirected to NUL. The CLI exits, but
        // `wait_with_output` then waits forever for pipe EOF. Files let us
        // collect output after waiting only for the direct CLI process.
        .stdout(std::process::Stdio::from(stdout))
        .stderr(std::process::Stdio::from(stderr));
    if let Some(runtime_root) = runtime_root {
        command
            .env("XDG_CACHE_HOME", runtime_root.join("cache"))
            .env("XDG_CONFIG_HOME", runtime_root.join("config"))
            .env("XDG_DATA_HOME", runtime_root.join("data"));
    }
    let mut child = command.spawn().expect("spawn al-explorer");
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        match child.try_wait().expect("poll al-explorer") {
            Some(status) => return collect_output(status, &stdout_path, &stderr_path),
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            None => {
                let _ = child.kill();
                let status = child.wait().expect("wait for killed al-explorer");
                let output = collect_output(status, &stdout_path, &stderr_path);
                panic!(
                    "`al-explorer {}` exceeded 40s\nstdout:\n{}\nstderr:\n{}\ndaemon log:\n{}",
                    args.join(" "),
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                    daemon_log(),
                );
            }
        }
    }
}

fn run_al_in(project: &std::path::Path, args: &[&str]) -> std::process::Output {
    run_al_in_with_runtime(project, args, None)
}

fn run_al(args: &[&str]) -> std::process::Output {
    run_al_in(&test_project_dir(), args)
}

fn collect_output(
    status: std::process::ExitStatus,
    stdout_path: &std::path::Path,
    stderr_path: &std::path::Path,
) -> std::process::Output {
    let stdout = std::fs::read(stdout_path).expect("read al-explorer stdout capture");
    let stderr = std::fs::read(stderr_path).expect("read al-explorer stderr capture");
    let _ = std::fs::remove_file(stdout_path);
    let _ = std::fs::remove_file(stderr_path);
    std::process::Output {
        status,
        stdout,
        stderr,
    }
}

fn daemon_log() -> String {
    const MAX_LOG_TAIL_BYTES: usize = 32 * 1024;
    #[cfg(windows)]
    let data_root = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from);
    #[cfg(not(windows))]
    let data_root = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .map(|home| home.join(".local").join("share"))
        });
    let Some(data_root) = data_root else {
        return "<local data directory unavailable>".to_string();
    };
    let path = data_root.join("al-lsp").join("logs").join("al-lsp.log");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => return format!("<cannot read {}: {error}>", path.display()),
    };
    let start = bytes.len().saturating_sub(MAX_LOG_TAIL_BYTES);
    let prefix = if start > 0 {
        format!("<last {MAX_LOG_TAIL_BYTES} bytes of {}>\n", path.display())
    } else {
        String::new()
    };
    prefix + &String::from_utf8_lossy(&bytes[start..])
}

/// Run `al-explorer <args>` in the fixture project; return (success, stdout+stderr).
fn al(args: &[&str]) -> (bool, String) {
    let out = run_al(args);
    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), combined)
}

fn assert_contains(args: &[&str], needle: &str, expect_success: bool) {
    let (ok, out) = al(args);
    assert_eq!(
        ok,
        expect_success,
        "`al-explorer {}` returned the wrong quality-gate status:\n{out}",
        args.join(" "),
    );
    assert!(
        out.contains(needle),
        "`al-explorer {}` output missing {needle:?}:\n{out}",
        args.join(" ")
    );
}

#[test]
fn subscriber_listing_trace_and_lint_agree_on_the_same_handlers() {
    use subscribers::{LISTENERS, TABLE_HANDLERS};
    let project = subscribers::project();
    let run = |args: &[&str]| run_al_in(project.path(), args);
    let listed = run(&["--json", "subscribers", ""]);
    let traced = run(&["--json", "trace", "OnAfterModifyEvent"]);
    let published = run(&["--json", "events", "OnDeliveryPlanned"]);
    let internal = run(&["--json", "trace", "OnDeliveryPlanned"]);
    let linted = run(&["--json", "lint", "--all"]);
    let unused = run(&["--json", "dead-code"]);
    let _ = run(&["daemon-shutdown"]);
    let parse = |output: std::process::Output| {
        serde_json::from_slice::<Vec<serde_json::Value>>(&output.stdout)
            .unwrap_or_else(|error| panic!("{error}: {output:?}"))
    };
    let unused = parse(unused);
    assert!(
        unused
            .iter()
            .all(|row| row["k"] != "subscriber" && row["kind"] != "subscriber"),
        "live handlers: {unused:#?}"
    );
    let rows = parse(listed);
    assert_eq!(rows.len(), TABLE_HANDLERS.len() + 5, "{rows:#?}");
    let mut handlers = BTreeSet::new();
    for row in &rows {
        assert_eq!(row["resolved"], true, "{row}");
        let name = row["methodName"].as_str().unwrap();
        if name == "PlanDelivery" {
            assert_eq!(row["targetObjectName"], "Delivery, Hub");
            assert_eq!(row["targetEventName"], "OnDeliveryPlanned");
        } else if name.starts_with("Dispatch") {
            assert_eq!(row["targetObjectName"], "Delivery, Hub");
            assert_eq!(row["targetEventName"], "On Year's End");
        } else {
            assert!(
                row["targetObjectName"]
                    .as_str()
                    .unwrap()
                    .eq_ignore_ascii_case("Produce Entry"),
                "{row}"
            );
            assert_eq!(row["targetEventName"], "OnAfterModifyEvent");
            assert!(handlers.insert(name));
        }
    }
    assert_eq!(
        handlers,
        TABLE_HANDLERS.iter().map(|(name, _)| *name).collect()
    );
    let published = parse(published);
    assert_eq!(published.len(), 1, "{published:?}");
    assert_eq!(published[0]["methodName"], "OnDeliveryPlanned");
    assert_eq!(published[0]["eventType"], "InternalEvent");
    let internal = parse(internal);
    assert!(
        internal
            .iter()
            .any(|row| { row["edgeType"] == "subscribes_to" && row["name"] == "PlanDelivery" }),
        "{internal:?}"
    );
    let trace = parse(traced);
    let traced: BTreeSet<_> = trace
        .iter()
        .filter(|row| row["edgeType"] == "subscribes_to")
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(traced, handlers);
    let reports = parse(linted);
    let report = reports
        .iter()
        .find(|item| item["file"].as_str().unwrap().ends_with(LISTENERS))
        .unwrap();
    let lines: Vec<_> = report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["code"] == "AL-NL003")
        .map(|item| item["line"].as_u64().unwrap())
        .collect();
    let source = std::fs::read_to_string(project.path().join(LISTENERS)).unwrap();
    let expected: Vec<_> = source
        .lines()
        .enumerate()
        .filter_map(|(i, line)| line.contains("Commit();").then_some(i as u64 + 1))
        .collect();
    assert_eq!(lines, expected, "{reports:#?}");
}

#[test]
fn cli_commands_use_the_real_project_daemon() {
    // This crate has its own version, so the product version is read from
    // al-explorer's manifest.
    let product_version = include_str!("../../al-explorer/Cargo.toml")
        .lines()
        .find_map(|line| line.strip_prefix("version = \"")?.strip_suffix('"'))
        .expect("crates/al-explorer/Cargo.toml has a version line");
    assert_contains(&["version"], &format!("al {product_version}"), true);

    let cases: &[(&[&str], &str, bool)] = &[
        (&["diag"], "symbolCount", true),
        (&["parse", "src/HelloWorld.al"], "0 errors", true),
        (&["symbols", "src/HelloWorld.al"], "Hello World", true),
        (&["metrics", "src/HelloWorld.al"], "cyclomatic", true),
        (
            &["format", "src/HelloWorld.al", "--check"],
            "already formatted",
            true,
        ),
        (&["search", "Hello"], "Hello World", true),
        (&["search", "Hello", "--json"], "\"id\": 50100", true),
        (
            &["source", "Hello World", "--kind", "codeunit", "--json"],
            "\"source_availability\": \"workspace_source\"",
            true,
        ),
        (
            &[
                "source",
                "Hello World",
                "--kind",
                "codeunit",
                "--procedure",
                "DoSomething",
                "--json",
            ],
            "\"proc_name\": \"DoSomething\"",
            true,
        ),
        (
            &[
                "source",
                "Hello World",
                "--kind",
                "codeunit",
                "--list-procedures",
                "--json",
            ],
            "\"signature\"",
            true,
        ),
        // A wrong member name must offer the ones that exist rather than
        // dead-ending, so the agent's next call can be the right one.
        (
            &[
                "source",
                "Hello World",
                "--kind",
                "codeunit",
                "--procedure",
                "DoSomethin",
                "--json",
            ],
            "DoSomething",
            false,
        ),
        (
            &["location", "Hello World", "--kind", "codeunit", "--json"],
            "\"path\"",
            true,
        ),
        // The projection envelope: `total` and `truncated` travel with a
        // limited list so a page is not read as a complete answer.
        (
            &[
                "--json", "--limit", "1", "--fields", "name", "search", "Hello",
            ],
            "\"truncated\"",
            true,
        ),
        (
            &["--compact", "--limit", "1", "search", "Hello"],
            "{\"items\":",
            true,
        ),
        (&["tests"], "test codeunit", true),
        (&["dead-code"], "DEAD CODE", false),
        (&["sql-scan"], "anti-pattern", false),
    ];
    for (args, needle, expect_success) in cases {
        assert_contains(args, needle, *expect_success);
    }

    let (lint_ok, lint_output) = al(&["lint", "src/HelloWorld.al"]);
    assert!(
        !lint_ok,
        "lint must use a failing exit status when it finds a warning:\n{lint_output}"
    );
    assert!(
        lint_output.contains("AL-NL010") && lint_output.contains("1 diagnostic"),
        "lint must report the fixture's unused local with its stable code:\n{lint_output}"
    );

    for (args, needle) in [
        (
            &["lint", "src/HelloWorld.al", "--json"][..],
            "\"code\": \"AL-NL010\"",
        ),
        (&["dead-code", "--json"][..], "\"confidence\": \"high\""),
        (&["sql-scan", "--json"][..], "\"findSetWithoutFilters\""),
        (
            &["parse", "../syntax_errors/ErrorCases.al", "--json"][..],
            "\"errors\":",
        ),
        (
            &["folding", "src/HelloWorld.al", "--json"][..],
            "\"startLine\":",
        ),
        (
            &["tokens", "src/HelloWorld.al", "--json"][..],
            "\"deltaLine\":",
        ),
    ] {
        let (ok, output) = al(args);
        let expected_success = matches!(args[0], "folding" | "tokens");
        assert_eq!(
            ok,
            expected_success,
            "`al-explorer {}` returned the wrong JSON-mode status:\n{output}",
            args.join(" ")
        );
        assert!(
            output.contains(needle),
            "`al-explorer {}` JSON output missing {needle:?}:\n{output}",
            args.join(" ")
        );
    }
}

#[test]
fn cli_source_rejects_an_unknown_kind() {
    let (ok, output) = al(&["source", "Hello World", "--kind", "codeunitt"]);
    assert!(!ok, "invalid kind unexpectedly succeeded:\n{output}");
    assert!(
        output.contains("Unknown AL object kind 'codeunitt'"),
        "invalid-kind error was not actionable:\n{output}"
    );
}

/// The daemon refuses a path outside the project it loaded, because the same
/// dispatchers answer MCP callers. A person running the CLI can read their own
/// files, so a read-only command sends the text it read and gets its answer.
#[test]
fn a_read_only_command_answers_for_a_file_outside_the_project() {
    let outside = tempfile::tempdir().expect("create a directory outside the project");
    let file = outside.path().join("ErrorCases.al");
    std::fs::write(&file, "codeunit 50123 Broken\n{\n    procedure\n}\n").expect("write fixture");

    let (ok, output) = al(&["parse", file.to_str().expect("UTF-8 path"), "--json"]);
    assert!(
        !ok,
        "a file with syntax errors must exit non-zero:\n{output}"
    );
    assert!(
        output.contains("\"errors\":") && !output.contains("outside the project"),
        "parse outside the project must answer from the text the CLI read:\n{output}"
    );
}

/// The other half of the same rule: a command that rewrites the file it names
/// stays refused outside the project, and says which project it is confined to.
#[test]
fn formatting_a_file_outside_the_project_is_refused() {
    let outside = tempfile::tempdir().expect("create a directory outside the project");
    let file = outside.path().join("Unformatted.al");
    let source = "codeunit 50124 Ugly\n{\n        procedure X()\n    begin\n    end;\n}\n";
    std::fs::write(&file, source).expect("write fixture");

    let (ok, output) = al(&["format", file.to_str().expect("UTF-8 path")]);
    assert!(!ok, "formatting outside the project must fail:\n{output}");
    assert!(
        output.contains("outside the project")
            && output.contains(
                test_project_dir()
                    .to_str()
                    .expect("fixture project path is UTF-8")
            ),
        "the refusal must name the project the daemon is confined to:\n{output}"
    );
    assert_eq!(
        std::fs::read_to_string(&file).expect("read fixture back"),
        source,
        "a refused format must not have rewritten the file"
    );
}

/// The daemon read the workspace once at startup, so a file written or edited
/// after its first request was invisible until it exited: an agent that
/// created an object and then looked it up was told it did not exist.
#[test]
fn a_running_daemon_sees_files_written_after_it_started() {
    let project = isolated_test_project();
    let search = |name: &str| {
        let output = run_al_in(project.path(), &["--json", "search", name]);
        assert!(output.status.success(), "search {name} failed: {output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    // The first request starts the daemon and indexes the fixture.
    assert!(!search("Written Later").contains("Written Later"));

    let path = project.path().join("src").join("WrittenLater.Codeunit.al");
    std::fs::write(&path, "codeunit 50190 \"Written Later\"\n{\n}\n").expect("write");
    let found = search("Written Later");

    std::fs::write(&path, "codeunit 50190 \"Renamed Later\"\n{\n}\n").expect("rewrite");
    let renamed = search("Later");

    let destination = project.path().join("Moved.Codeunit.al");
    std::fs::rename(&path, &destination).expect("move");
    let moved = run_al_in(
        project.path(),
        &["--json", "source", "Renamed Later", "--kind", "codeunit"],
    );
    std::fs::remove_file(&destination).expect("delete");
    let deleted = search("Later");
    let _ = run_al_in(project.path(), &["daemon-shutdown"]);

    assert!(found.contains("Written Later"), "a new file: {found}");
    assert!(moved.status.success(), "a moved file: {moved:?}");
    let source: serde_json::Value = serde_json::from_slice(&moved.stdout).unwrap();
    assert_eq!(source["range"]["f"], "Moved.Codeunit.al");
    assert!(
        renamed.contains("Renamed Later") && !renamed.contains("Written Later"),
        "an edited file: {renamed}"
    );
    assert!(
        !deleted.contains("Renamed Later"),
        "a deleted file: {deleted}"
    );
}

/// A source file the index cannot read may hold the ID, so `free-ids` refuses
/// and names it. A search answers with the warning on stderr, so its JSON
/// stays readable.
#[test]
fn commands_name_the_source_files_missing_from_the_index() {
    let project = isolated_test_project();
    let path = project.path().join("src").join("Damaged.Codeunit.al");
    let run = |args: &[&str]| {
        let output = run_al_in(project.path(), args);
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let free_ids = ["--json", "free-ids", "--kind", "codeunit"];
    let complete = run(&free_ids);
    std::fs::write(&path, b"codeunit 50190 Damaged { } // \xff").expect("write");
    let refused = run(&free_ids);
    let search = run(&["--json", "search", "Hello World"]);
    std::fs::remove_file(&path).expect("delete");
    let repaired = run(&free_ids);
    let _ = run_al_in(project.path(), &["daemon-shutdown"]);

    assert!(
        !refused.0 && format!("{}{}", refused.1, refused.2).contains("Damaged.Codeunit.al"),
        "{refused:?}"
    );
    assert!(search.0, "{search:?}");
    serde_json::from_str::<serde_json::Value>(&search.1).expect("stdout is JSON");
    assert!(
        search.1.contains("Hello World") && search.2.contains("Damaged.Codeunit.al"),
        "{search:?}"
    );
    assert!(complete.0 && complete.2.is_empty(), "{complete:?}");
    assert_eq!(repaired, complete);
}

/// The daemon opens every file it scanned at startup as a document, and the
/// per-file commands read that document. The refresh updated the index only,
/// so `symbols` on an edited file kept listing the procedures it had when the
/// daemon started.
#[test]
fn a_per_file_command_sees_an_edit_made_after_the_daemon_started() {
    let project = isolated_test_project();
    let path = project.path().join("src").join("Edited.Codeunit.al");
    let write = |procedure: &str| {
        std::fs::write(
            &path,
            format!(
                "codeunit 50191 Edited\n{{\n    procedure {procedure}()\n    begin\n    end;\n}}\n"
            ),
        )
        .expect("write");
    };
    let symbols = || {
        let output = run_al_in(project.path(), &["symbols", "src/Edited.Codeunit.al"]);
        assert!(output.status.success(), "symbols failed: {output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    write("First");
    let before = symbols();
    write("Second");
    let after = symbols();
    let _ = run_al_in(project.path(), &["daemon-shutdown"]);

    assert!(before.contains("First"), "{before}");
    assert!(
        after.contains("Second") && !after.contains("First"),
        "{after}"
    );
}

/// The daemon read `app.json` once at startup. After `application` was edited
/// on disk, `download-symbols` against the same daemon still asked for the old
/// minimum versions and reported the old packages as already present, until
/// `daemon-shutdown`. `deps` reads the same in-memory manifest through
/// `AlProject::all_dependencies`. Both edits keep the file's length, the case
/// a size and mtime comparison can miss.
#[test]
fn a_running_daemon_sees_an_app_json_edit() {
    let project = isolated_test_project();
    let deps = || {
        let output = run_al_in(project.path(), &["--json", "deps"]);
        assert!(output.status.success(), "deps failed: {output:?}");
        let value: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("deps returns JSON");
        let base_application = value["all"]
            .as_array()
            .expect("deps lists every dependency")
            .iter()
            .find(|dependency| dependency["name"] == "Base Application")
            .map(|dependency| dependency["version"].clone());
        (value["project"]["version"].clone(), base_application)
    };
    let before = deps();

    let manifest = project.path().join("app.json");
    let text = std::fs::read_to_string(&manifest).expect("read app.json");
    let edited = text
        .replace(
            "\"application\": \"26.5.0.0\"",
            "\"application\": \"27.0.0.0\"",
        )
        .replace("\"version\": \"1.0.0.0\"", "\"version\": \"2.0.0.0\"");
    assert_eq!(edited.len(), text.len(), "both edits keep the length");
    assert_ne!(edited, text, "the fixture app.json has no field to edit");
    std::fs::write(&manifest, edited).expect("rewrite app.json");
    let after = deps();
    let _ = run_al_in(project.path(), &["daemon-shutdown"]);

    assert_eq!(
        before,
        (
            serde_json::json!("1.0.0.0"),
            Some(serde_json::json!("26.5.0.0"))
        )
    );
    assert_eq!(
        after,
        (
            serde_json::json!("2.0.0.0"),
            Some(serde_json::json!("27.0.0.0"))
        ),
        "the edited app.json"
    );
}

/// A symbol package declaring one table, as a `.app` file holds it.
fn table_package(app_id: &str, name: &str, table_id: i32, table: &str) -> Vec<u8> {
    symbol_package(
        app_id,
        name,
        serde_json::json!({
            "Tables": [{ "Id": table_id, "Name": table, "Fields": [], "Methods": [] }]
        }),
    )
}

/// A symbol package holding `symbols` as its `SymbolReference.json`.
fn symbol_package(app_id: &str, name: &str, symbols: serde_json::Value) -> Vec<u8> {
    symbol_package_with_source(app_id, name, symbols, &[])
}

/// A page binding comes from the workspace. A codeunit's local variable and
/// Database:: expression exist only in the source of the downloaded package.
#[test]
fn table_impact_combines_workspace_and_wrapped_package_source() {
    let project = isolated_test_project();
    let packages = project.path().join(".alpackages");
    std::fs::create_dir_all(&packages).unwrap();
    let path = packages.join("Tests_Queue Library_1.0.0.0.app");
    let package = symbol_package_with_source(
        "00000000-0000-0000-0000-0000000001c2",
        "Queue Library",
        serde_json::json!({
            "Tables": [{"Id": 50800, "Name": "Zed Queue", "Fields": [], "Methods": []}],
            "Codeunits": [{"Id": 50801, "Name": "Package Reader", "Methods": []}]
        }),
        &[(
            "src/Reader.Codeunit.al",
            concat!(
                "#if not CLEAN29\r\n\u{feff}// Header\r\n",
                "codeunit 50801 \"Package Reader\"\n{\n",
                "    procedure ReadQueue(): Integer\n",
                "    var Q: Record \"Zed Queue\";\n",
                "    begin\n        Q.Init();\n        exit(Database::\"Zed Queue\");\n",
                "    end;\n}\n#endif\n",
            ),
        )],
    );
    std::fs::write(&path, &package).unwrap();
    std::fs::write(
        project.path().join("src/Queue.Page.al"),
        "page 50800 \"Queue View\" { PageType = List; SourceTable = \"Zed Queue\"; }",
    )
    .unwrap();
    let args = ["--json", "impact", "--table", "--", "Zed Queue"];
    let outputs = [
        run_al_in(project.path(), &args),
        run_al_in(project.path(), &args),
    ];
    let _ = run_al_in(project.path(), &["daemon-shutdown"]);
    assert_eq!(std::fs::read(path).unwrap(), package);
    for output in outputs {
        assert!(output.status.success(), "impact failed: {output:?}");
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["totalImpacts"], 3, "{result}");
        let objects = result["objects"].as_array().unwrap();
        for (name, package, operation) in [
            ("Queue View", "workspace", "source_table"),
            ("Package Reader", "Queue Library", "record_variable"),
            ("Package Reader", "Queue Library", "database_reference"),
        ] {
            assert!(
                objects.iter().any(|object| {
                    object["objectName"] == name
                        && object["package"] == package
                        && object["impacts"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|site| site["operation"] == operation)
                }),
                "{name} {operation}: {result}"
            );
        }
    }
}

/// The daemon listed `.alpackages` once at startup, so a package copied in by
/// hand, by `git pull` or by the VS Code AL extension's download was missing
/// from `packages` and from every symbol lookup until `daemon-shutdown`.
#[test]
fn a_running_daemon_sees_a_package_copied_into_alpackages() {
    let project = isolated_test_project();
    let package_names = || {
        let output = run_al_in(project.path(), &["--json", "packages"]);
        assert!(output.status.success(), "packages failed: {output:?}");
        let value: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("packages returns JSON");
        let mut names: Vec<String> = value
            .as_array()
            .expect("packages lists the loaded packages")
            .iter()
            .filter_map(|package| package["name"].as_str().map(str::to_string))
            .collect();
        names.sort();
        names
    };
    let before = package_names();

    let packages = project.path().join(".alpackages");
    std::fs::create_dir_all(&packages).expect("create .alpackages");
    std::fs::write(
        packages.join("Tests_Copied Package_1.0.0.0.app"),
        table_package(
            "00000000-0000-0000-0000-0000000001c1",
            "Copied Package",
            50_142,
            "Copied Package Table",
        ),
    )
    .expect("copy the package");
    let after = package_names();
    let table = run_al_in(project.path(), &["--json", "by-id", "table", "50142"]);
    let _ = run_al_in(project.path(), &["daemon-shutdown"]);

    assert!(
        !before.contains(&"Copied Package".to_string()),
        "{before:?}"
    );
    assert!(after.contains(&"Copied Package".to_string()), "{after:?}");
    assert!(table.status.success(), "by-id failed: {table:?}");
    let table = String::from_utf8_lossy(&table.stdout);
    assert!(table.contains("Copied Package Table"), "{table}");
}

/// `test-run <id>` without `--name` left the daemon filling `codeunitName`
/// with the ID as a string, and the interpreter then used "50145" as the
/// current object, so an unqualified call to a sibling procedure failed with
/// `object '50145' not found in workspace`.
#[test]
fn test_run_by_id_alone_resolves_a_sibling_call() {
    let project = isolated_test_project();
    std::fs::write(
        project.path().join("src").join("SiblingTest.Codeunit.al"),
        r#"codeunit 50145 "Sibling Call Test"
{
    Subtype = Test;

    [Test]
    procedure TestCallsSibling()
    var
        Total: Integer;
    begin
        Total := AddOne(1);
        if Total <> 2 then
            Error('sibling call returned %1', Total);
    end;

    local procedure AddOne(Input: Integer): Integer
    begin
        exit(Input + 1);
    end;
}
"#,
    )
    .expect("write the sibling-call fixture");

    let output = run_al_in(project.path(), &["test-run", "50145"]);
    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    let _ = run_al_in(project.path(), &["daemon-shutdown"]);

    assert!(
        !combined.contains("not found in workspace"),
        "the ID must not be used as an object name:\n{combined}"
    );
    assert!(
        output.status.success(),
        "`test-run 50145` failed:\n{combined}"
    );
}

/// An ordinary codeunit, an ID nothing declares, a test of a package and a
/// test that needs a server all got the same skip text and exit code 4. The
/// first two are errors. The other two stay skips, and the package is named.
#[test]
fn test_run_tells_apart_the_four_targets_it_cannot_run_locally() {
    let project = isolated_test_project();
    for (file, source) in [
        (
            "Ordinary.Codeunit.al",
            "codeunit 50146 Ordinary { procedure Foo() begin end; }",
        ),
        (
            "ServerTest.Codeunit.al",
            r#"codeunit 50147 "Server Tests"
{
    Subtype = Test;

    [Test]
    procedure NeedsServer()
    var
        Client: HttpClient;
        Response: HttpResponseMessage;
    begin
        Client.Get('https://example.invalid', Response);
    end;
}
"#,
        ),
    ] {
        std::fs::write(project.path().join("src").join(file), source).expect("write the fixture");
    }
    let packages = project.path().join(".alpackages");
    std::fs::create_dir_all(&packages).expect("create .alpackages");
    std::fs::write(
        packages.join("Tests_Packaged Tests_1.0.0.0.app"),
        symbol_package(
            "00000000-0000-0000-0000-0000000001c2",
            "Packaged Tests",
            serde_json::json!({
                "Codeunits": [{
                    "Id": 50148,
                    "Name": "Pkg Tests",
                    "Properties": [{ "Name": "Subtype", "Value": "Test" }],
                    "Methods": [
                        { "Name": "Packaged", "Attributes": [{ "Name": "Test", "Arguments": [] }] }
                    ]
                }]
            }),
        ),
    )
    .expect("write the package");

    let run = |args: &[&str]| {
        let output = run_al_in(project.path(), args);
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        (output.status.code(), text)
    };
    let mut answers = Vec::new();
    for id in ["50146", "59999", "50147", "50148"] {
        answers.push((id, run(&["test-run", id]), run(&["--json", "test-run", id])));
    }
    let _ = run_al_in(project.path(), &["daemon-shutdown"]);

    let in_package = "Codeunit 50148 'Pkg Tests' is in package 'Packaged Tests'";
    for (id, text, json) in answers {
        for (code, output) in [text, json] {
            let (expected_code, expected_text) = match id {
                "50146" => (1, "codeunit 50146 'Ordinary' is not a test codeunit"),
                "59999" => (1, "no codeunit with ID 59999"),
                "50147" => (4, "pass --live"),
                _ => (4, in_package),
            };
            assert_eq!(code, Some(expected_code), "{id}: {output}");
            assert!(output.contains(expected_text), "{id}: {output}");
            assert_eq!(
                output.contains("pass --live"),
                expected_code == 4,
                "{id}: {output}"
            );
            assert_eq!(output.contains(in_package), id == "50148", "{id}: {output}");
        }
    }
}

/// A project with a local test and a test that routes to live BC, and no
/// launch config. `test-run-all` used to abort with "No launch config found"
/// before running anything. Now the local test runs, the live test is reported
/// as skipped and the exit code stays zero.
#[test]
fn test_run_all_runs_local_tests_and_skips_live_bc_tests_without_a_launch_config() {
    let project = isolated_test_project();
    let src = project.path().join("src");
    std::fs::write(
        src.join("LocalPass.Codeunit.al"),
        r#"codeunit 50151 "Local Pass Test"
{
    Subtype = Test;

    [Test]
    procedure TestLocalPasses()
    begin
        if 1 + 1 <> 2 then
            Error('arithmetic broke');
    end;
}
"#,
    )
    .expect("write the local fixture");
    std::fs::write(
        src.join("LiveOnly.Codeunit.al"),
        r#"codeunit 50152 "Live Only Test"
{
    Subtype = Test;

    [Test]
    procedure TestOpensAPage()
    begin
        Page.Run(Page::"Customer List");
    end;
}
"#,
    )
    .expect("write the live fixture");
    assert!(
        !project.path().join(".vscode").exists() && !project.path().join(".zed").exists(),
        "the fixture must have no launch config"
    );

    let output = run_al_in(
        project.path(),
        &["--json", "test-run-all", "--filter", "Test*"],
    );
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let _ = run_al_in(project.path(), &["daemon-shutdown"]);

    assert!(
        !stdout.contains("No launch config found") && !stderr.contains("No launch config found"),
        "the run aborted on the missing launch config:\n{stdout}\n{stderr}"
    );
    assert!(
        output.status.success(),
        "skipped live tests must not fail the run (exit {:?}):\n{stdout}\n{stderr}",
        output.status.code()
    );
    let json: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("test-run-all --json is not JSON ({error}):\n{stdout}"));
    let methods: Vec<&serde_json::Value> = json
        .pointer("/summaries")
        .and_then(|results| results.as_array())
        .map(|results| {
            results
                .iter()
                .flat_map(|codeunit| codeunit["methods"].as_array().into_iter().flatten())
                .collect()
        })
        .unwrap_or_default();
    let status_of = |name: &str| {
        methods
            .iter()
            .find(|method| method["name"] == name)
            .unwrap_or_else(|| panic!("{name} missing from the results:\n{stdout}"))
    };
    assert_eq!(status_of("TestLocalPasses")["status"], "pass", "{stdout}");
    let live = status_of("TestOpensAPage");
    assert_eq!(live["status"], "skip", "{stdout}");
    assert!(
        live["error"]
            .as_str()
            .is_some_and(|message| message.contains("pass --live")),
        "{stdout}"
    );
}

/// A live run for a tenant the registry does not list exits 3 and runs no
/// test, and the options of a live run do nothing without `--live`.
#[test]
fn a_live_test_run_is_refused_for_an_unlisted_tenant() {
    let project = isolated_test_project();
    std::fs::write(
        project.path().join("src/LiveOnly.Codeunit.al"),
        "codeunit 50152 \"Live Only Test\"\n{\n    Subtype = Test;\n\n    [Test]\n    procedure TestOpensAPage()\n    begin\n        Page.Run(Page::\"Customer List\");\n    end;\n}\n",
    )
    .expect("write the live fixture");
    std::fs::create_dir(project.path().join(".vscode")).expect("create .vscode");
    std::fs::write(
        project.path().join(".vscode/launch.json"),
        r#"{"version":"0.2.0","configurations":[{"name":"Cloud","type":"al","request":"launch","environmentType":"Sandbox","environmentName":"Sandbox","tenant":"00000000-0000-4000-8000-000000000001"}]}"#,
    )
    .expect("write the launch configuration");

    let run = |args: &[&str]| {
        let output = run_al_in(project.path(), args);
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        (output.status.code(), text)
    };
    let one = run(&["test-run", "50152", "--live"]);
    let all = run(&["test-run-all", "--live"]);
    let without = run(&["test-run", "50152", "--company", "CRONUS"]);
    let _ = run_al_in(project.path(), &["daemon-shutdown"]);

    for (code, text) in [one, all] {
        assert_eq!(code, Some(3), "{text}");
        assert!(!text.contains("passed"), "{text}");
    }
    assert_eq!(without.0, Some(2), "{}", without.1);
    assert!(without.1.contains("--live"), "{}", without.1);
}

/// `collect_permissions` stopped failing on the first unparseable `.al` and
/// started skipping it, but the CLI read only `content` and `objectCount`, so
/// a project with one work-in-progress file got a permission set that omits
/// that object and says nothing about it.
#[test]
fn permissions_names_the_files_it_could_not_read() {
    let project = isolated_test_project();
    std::fs::write(
        project.path().join("src").join("Unfinished.Codeunit.al"),
        "codeunit 50199 Unfinished { procedure Incomplete(\n",
    )
    .expect("write the unparsable fixture");

    let output = run_al_in(project.path(), &["permissions", "--name", "Smoke Perms"]);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let json = run_al_in(
        project.path(),
        &["--json", "permissions", "--name", "Smoke Perms"],
    );
    let json_out = String::from_utf8_lossy(&json.stdout).into_owned();
    let _ = run_al_in(project.path(), &["daemon-shutdown"]);

    assert!(
        stderr.contains("Unfinished.Codeunit.al"),
        "the skipped file must be named:\n{stderr}"
    );
    assert!(
        json_out.contains("\"skipped\""),
        "the JSON result must carry the skips:\n{json_out}"
    );
}

/// The audit stopped failing on a grant clause it could not read and started
/// recording it in `parseIssues`, but `cmd_permission_audit` read only
/// coverage and the two over-grant lists, so a permission set whose clause was
/// dropped was reported as clean.
#[test]
fn permission_audit_names_the_clauses_it_could_not_read() {
    let project = isolated_test_project();
    std::fs::write(
        project.path().join("src").join("BadPerms.PermissionSet.al"),
        r#"permissionset 50198 "Bad Perms"
{
    Assignable = true;
    Permissions = notakind "Whatever" = X;
}
"#,
    )
    .expect("write the unreadable clause fixture");

    let output = run_al_in(project.path(), &["permission-audit"]);
    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    let json = run_al_in(project.path(), &["--json", "permission-audit"]);
    let json_out = String::from_utf8_lossy(&json.stdout).into_owned();
    let _ = run_al_in(project.path(), &["daemon-shutdown"]);

    assert!(
        combined.contains("could not read") && combined.contains("Bad Perms"),
        "the unreadable clause must be named:\n{combined}"
    );
    assert!(
        json_out.contains("\"parseIssues\""),
        "the JSON result must carry the parse issues:\n{json_out}"
    );
}

/// The rename used to leave `Z := Z + 2`, which compiles and turns the total
/// from 42 into 2. `rename_binding.rs` has the language server side.
#[test]
fn a_rename_that_captures_a_global_is_refused_and_leaves_the_file_alone() {
    const PROBE: &str = r#"codeunit 50110 Probe
{
    Subtype = Test;
    var
        Z: Integer;

    [Test]
    procedure VerifyTotal()
    var
        Counter: Integer;
    begin
        Z := 40;
        Counter := Z + 2;
        if Counter <> 42 then
            Error('Expected 42, got %1', Counter);
    end;
}
"#;
    let project = tempfile::tempdir().unwrap();
    let file = project.path().join("Test.al");
    std::fs::copy(
        test_project_dir().join("app.json"),
        project.path().join("app.json"),
    )
    .unwrap();
    std::fs::write(&file, PROBE).unwrap();
    let run = |args: &[&str]| {
        let output = run_al_in(project.path(), args);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), text)
    };

    let refused = run(&["--compact", "rename", "Test.al", "10", "10", "Z"]);
    let after_refusal = std::fs::read_to_string(&file).unwrap();
    let accepted = run(&["--compact", "rename", "Test.al", "10", "10", "Total"]);
    let test_run = run(&["--compact", "test-run", "50110"]);
    let _ = run(&["daemon-shutdown"]);

    assert!(!refused.0, "{}", refused.1);
    assert!(
        refused
            .1
            .contains("would change the meaning of 'Z' at Test.al:12"),
        "{}",
        refused.1
    );
    assert_eq!(after_refusal, PROBE);
    assert!(accepted.0, "{}", accepted.1);
    assert!(test_run.0, "the test still passes: {}", test_run.1);
}

/// Writes `source` as the only file of a project, runs each command there and
/// returns whether it succeeded with its output, and the text of the file at
/// the end.
fn run_on_one_file(source: &str, commands: &[&[&str]]) -> (Vec<(bool, String)>, String) {
    let project = tempfile::tempdir().unwrap();
    let file = project.path().join("Test.al");
    std::fs::copy(
        test_project_dir().join("app.json"),
        project.path().join("app.json"),
    )
    .unwrap();
    std::fs::write(&file, source).unwrap();
    let results = commands
        .iter()
        .map(|args| {
            let output = run_al_in(project.path(), args);
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            (output.status.success(), text)
        })
        .collect();
    let _ = run_al_in(project.path(), &["daemon-shutdown"]);
    (results, std::fs::read_to_string(&file).unwrap())
}

/// A name of 121 characters was written into the file, which then no longer
/// compiled, and `a×b` was written without the quotes it needs.
#[test]
fn a_rename_writes_names_that_compile_and_refuses_the_others() {
    const SOURCE: &str = r#"codeunit 50104 Demo
{
    procedure First()
    var
        Total: Integer;
    begin
        Total := 1;
    end;
}
"#;
    let long = "x".repeat(121);
    let object = "x".repeat(31);
    let (results, text) = run_on_one_file(
        SOURCE,
        &[
            &["rename", "Test.al", "5", "9", &long],
            &["rename", "Test.al", "1", "17", &object],
            &["rename", "Test.al", "5", "9", ""],
            &["rename", "Test.al", "5", "9", "a×b"],
        ],
    );
    for (result, says) in results.iter().zip([
        "it is 121 characters long, and the compiler allows 120",
        "it is 31 characters long, and the compiler allows 30 for the name of a codeunit",
        "a name cannot be empty",
    ]) {
        assert!(!result.0 && result.1.contains(says), "{}", result.1);
    }
    assert!(results[3].0, "{}", results[3].1);
    assert_eq!(text, SOURCE.replace("Total", "\"a×b\""));
}

/// The writer compares the file with the text the daemon read, so a byte order
/// mark and the line ends have to survive that path. With carriage returns
/// alone the rename answered `null`.
#[test]
fn a_rename_keeps_the_byte_order_mark_and_the_line_ends() {
    const SOURCE: &str = "codeunit 50104 Demo\n{\n    // First\n    procedure First()\n    begin\n        First();\n    end;\n}\n";
    for (mark, line_end) in [("", "\r"), ("\u{feff}", "\r\n"), ("\u{feff}", "\r")] {
        let object_column = if mark.is_empty() { "17" } else { "18" };
        let source = format!("{mark}{}", SOURCE.replace('\n', line_end));
        let (results, text) = run_on_one_file(
            &source,
            &[
                &["rename", "Test.al", "6", "10", "Second"],
                &["rename", "Test.al", "1", object_column, "Sample"],
                &["format", "--check", "Test.al"],
            ],
        );
        for (done, output) in &results {
            assert!(done, "{line_end:?}: {output}");
        }
        assert_eq!(
            text,
            source
                .replace("First()", "Second()")
                .replace("Demo", "Sample")
        );
    }
}

/// The rename used to leave the old name in the `[HandlerFunctions]` string,
/// and the test was then skipped.
#[test]
fn a_renamed_handler_still_serves_its_test() {
    const SOURCE: &str = r#"codeunit 50104 HandlerDemo
{
    Subtype = Test;

    [Test]
    [HandlerFunctions('MyMessage')]
    procedure TriggerDemo()
    begin
        Message('Test');
    end;

    [MessageHandler]
    procedure MyMessage(Msg: Text[1024])
    begin
    end;
}
"#;
    let (results, text) = run_on_one_file(
        SOURCE,
        &[
            &["--compact", "rename", "Test.al", "13", "17", "HandleTest"],
            &["--compact", "test-run", "50104"],
        ],
    );
    assert!(results[0].0, "{}", results[0].1);
    assert_eq!(text, SOURCE.replace("MyMessage", "HandleTest"));
    assert!(results[1].0, "{}", results[1].1);
    assert!(results[1].1.contains("\"passed\":1"), "{}", results[1].1);
}

/// A call that spells an accented name in the other letter case was missed by
/// rename and dead code, and its test was skipped as one for live Business
/// Central.
#[test]
fn an_accented_call_in_the_other_letter_case_is_the_same_procedure() {
    const SOURCE: &str = r#"codeunit 50104 Demo
{
    Subtype = Test;

    [Test]
    procedure First()
    var
        "Größe": Integer;
    begin
        "über"("GRÖßE");
        if "größe" <> 7 then
            Error('%1', "Größe");
    end;

    local procedure "Über"(var "Ärger": Integer)
    begin
        "ärger" := 7;
    end;
}
"#;
    let (results, text) = run_on_one_file(
        SOURCE,
        &[
            &["--compact", "test-run", "50104"],
            &["--compact", "dead-code"],
            &["--compact", "rename", "Test.al", "15", "21", "Grow"],
            &["--compact", "test-run", "50104"],
        ],
    );
    assert!(results[0].1.contains("\"passed\":1"), "{}", results[0].1);
    assert!(!results[1].1.contains("Über"), "{}", results[1].1);
    assert!(results[2].0, "{}", results[2].1);
    assert_eq!(
        text,
        SOURCE
            .replace("\"über\"", "\"Grow\"")
            .replace("\"Über\"", "\"Grow\"")
    );
    assert!(results[3].1.contains("\"passed\":1"), "{}", results[3].1);
}

fn exported_codeunits(path: &std::path::Path) -> Vec<String> {
    use std::io::Read as _;
    let app = std::fs::read(path).unwrap();
    // The ZIP archive follows the 40 bytes of the NAVX header.
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&app[40..])).unwrap();
    let mut text = String::new();
    archive
        .by_name("SymbolReference.json")
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    let symbols: serde_json::Value =
        serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap();
    symbols["Codeunits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|codeunit| codeunit["Name"].as_str().unwrap().to_string())
        .collect()
}

/// The daemon builds natively when the official compiler is off. An edit of
/// `preprocessorSymbols` takes effect on the next build of the same daemon.
#[test]
fn a_daemon_native_build_follows_an_edit_of_the_preprocessor_symbols() {
    let project = tempfile::tempdir().unwrap();
    let write = |name: &str, text: &str| {
        let path = project.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let manifest = |symbols: &str| {
        format!(
            r#"{{"id":"10000000-1111-2222-3333-123456789abc","name":"Symbols","publisher":"Pub","version":"1.0.0.0","runtime":"15.0","idRanges":[{{"from":50100,"to":50199}}],"dependencies":[],"preprocessorSymbols":{symbols}}}"#
        )
    };
    write(".zed/settings.json", r#"{"al.useOfficialCompiler":false}"#);
    write(
        "src/Pick.al",
        "#if PICKONE\ncodeunit 50100 Ordinary { }\n#else\ncodeunit 50101 Other { }\n#endif\n",
    );
    let mut exported = Vec::new();
    for symbols in [r#"["PICKONE"]"#, "[]"] {
        write("app.json", &manifest(symbols));
        let output = run_al_in(project.path(), &["compile"]);
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        exported.push(exported_codeunits(
            &project.path().join("Pub_Symbols_1.0.0.0.app"),
        ));
    }
    let _ = run_al_in(project.path(), &["daemon-shutdown"]);
    assert_eq!(exported, [["Ordinary"], ["Other"]]);
}

#[test]
fn a_daemon_native_build_packs_the_current_resources() {
    let project = tempfile::tempdir().unwrap();
    for folder in [".zed", "src", "assets"] {
        std::fs::create_dir(project.path().join(folder)).unwrap();
    }
    let write = |name: &str, text: &str| std::fs::write(project.path().join(name), text).unwrap();
    write(".zed/settings.json", r#"{"al.useOfficialCompiler":false}"#);
    write("src/A.al", "codeunit 50100 A { }\n");
    write(
        "app.json",
        r#"{"id":"10000000-1111-2222-3333-123456789abc","name":"Files","publisher":"Pub","version":"1.0.0.0","runtime":"15.0","idRanges":[{"from":50100,"to":50199}],"resourceFolders":["assets"]}"#,
    );
    let mut packed = Vec::new();
    for text in ["first", "second"] {
        write("assets/Greeting.txt", text);
        let output = run_al_in(project.path(), &["compile"]);
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let app = std::fs::read(project.path().join("Pub_Files_1.0.0.0.app")).unwrap();
        // The ZIP archive follows the 40 bytes of the NAVX header.
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&app[40..])).unwrap();
        let mut entry = archive.by_name("resources/Greeting.txt").unwrap();
        packed.push(std::io::read_to_string(&mut entry).unwrap());
    }
    let _ = run_al_in(project.path(), &["daemon-shutdown"]);
    assert_eq!(packed, ["first", "second"]);
}

/// `profile analyze` tells an unreadable file, a capture with nothing in it,
/// hit counts and measured time apart, in the exit code and in the JSON.
#[test]
fn profile_analyze_reports_what_the_profile_holds() {
    let project = isolated_test_project();
    let measured = include_str!("../../al-types/src/testdata/cdx-sampling.alcpuprofile");
    let hits_only = r#"{"nodes":[{"id":1,"callFrame":{"functionName":"Probe"},"hitCount":500}]}"#;
    // Name, content, exit code, state, timing source, number of hotspots.
    let cases = [
        ("broken", "{", 1, "invalid", None, 0),
        ("null", "null", 1, "invalid", None, 0),
        ("other", r#"{"any":"value"}"#, 1, "invalid", None, 0),
        ("nodes", r#"{"nodes":42}"#, 1, "invalid", None, 0),
        ("no-session", r#"{"kind":1}"#, 1, "empty", None, 0),
        ("hits", hits_only, 0, "estimated", Some("hitCount"), 1),
        ("cdx", measured, 0, "measured", Some("timeDeltas"), 17),
    ];
    let runs: Vec<_> = cases
        .iter()
        .map(|(name, content, ..)| {
            let file = format!("{name}.alcpuprofile");
            let path = project.path().join(&file);
            std::fs::write(&path, content).unwrap();
            let json = run_al_in(project.path(), &["--json", "profile", "analyze", &file]);
            let text = run_al_in(project.path(), &["profile", "analyze", &file]);
            (json, text, std::fs::read_to_string(&path).unwrap())
        })
        .collect();
    let _ = run_al_in(project.path(), &["daemon-shutdown"]);

    for ((name, content, code, state, source, hotspots), (json, text, kept)) in
        cases.into_iter().zip(runs)
    {
        let stdout = String::from_utf8_lossy(&json.stdout);
        assert_eq!(json.status.code(), Some(code), "{name}: {stdout}");
        let result: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(result["state"], state, "{name}: {result}");
        assert_eq!(result["timingSource"].as_str(), source, "{name}: {result}");
        assert_eq!(
            result["hotspots"].as_array().unwrap().len(),
            hotspots,
            "{name}: {result}"
        );
        assert_eq!(kept, content, "{name} is kept as it was");

        let shown = format!(
            "{}{}",
            String::from_utf8_lossy(&text.stdout),
            String::from_utf8_lossy(&text.stderr)
        );
        assert_eq!(text.status.code(), Some(code), "{name}: {shown}");
        let message = result["message"].as_str().unwrap();
        assert!(
            !message.is_empty() && shown.contains(message),
            "{name}: {shown}"
        );
    }
}

/// A project with the symbol `FEATURE`, one file that sorts, one that sorts
/// only with that symbol and one that cannot be sorted.
fn unsorted_project() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    let manifest = std::fs::read_to_string(test_project_dir().join("app.json")).unwrap();
    let mut manifest: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    manifest["preprocessorSymbols"] = serde_json::json!(["FEATURE"]);
    let write = |name: &str, text: &str| std::fs::write(project.path().join(name), text).unwrap();
    write("app.json", &manifest.to_string());
    write("Wrapped.al", UNSORTED_WRAPPED);
    write("Feature.al", UNSORTED_FEATURE);
    write("Shared.al", UNSORTED_SHARED);
    project
}

const UNSORTED_WRAPPED: &str = "codeunit 50120 Wrapped\n{\n    procedure Z(I: Integer): Boolean\n    begin\n        exit(I in\n            [1, 2]);\n    end;\n\n    procedure A()\n    begin\n    end;\n}\n";
const SORTED_WRAPPED: &str = "codeunit 50120 Wrapped\n{\n    procedure A()\n    begin\n    end;\n\n    procedure Z(I: Integer): Boolean\n    begin\n        exit(I in\n            [1, 2]);\n    end;\n}\n";
const UNSORTED_FEATURE: &str = "codeunit 50121 Feature\n{\n#if FEATURE\n\n    procedure Z() begin end;\n    procedure A() begin end;\n#endif\n}\n";
const SORTED_FEATURE: &str = "codeunit 50121 Feature\n{\n#if FEATURE\n\n    procedure A() begin end;\n    procedure Z() begin end;\n#endif\n}\n";
const UNSORTED_SHARED: &str =
    "codeunit 50122 Shared\n{\n    procedure Z() begin end;\n    procedure A() begin end; }\n";
const SHARED_REASON: &str = "line 4 holds a member together with other code";

#[test]
fn sort_members_sorts_what_it_can_and_names_the_rest() {
    let project = unsorted_project();
    let read = |name: &str| std::fs::read_to_string(project.path().join(name)).unwrap();
    let run = |args: &[&str]| run_al_in(project.path(), args);
    let text = |output: &std::process::Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };

    let refused = run(&["sort-members", "Shared.al"]);
    let single = run(&["sort-members", "Wrapped.al"]);
    let after_single = read("Wrapped.al");
    std::fs::write(project.path().join("Wrapped.al"), UNSORTED_WRAPPED).unwrap();
    let dry_run = run(&["--json", "sort-members", "--all", "--dry-run"]);
    let after_dry_run = read("Wrapped.al");
    let all = run(&["sort-members", "--all"]);
    let again = run(&["--json", "sort-members", "--all"]);
    let _ = run(&["daemon-shutdown"]);

    assert!(!refused.status.success());
    assert!(text(&refused).contains(SHARED_REASON), "{}", text(&refused));
    assert!(single.status.success(), "{}", text(&single));
    assert_eq!(after_single, SORTED_WRAPPED);

    assert_eq!(after_dry_run, UNSORTED_WRAPPED);
    let dry_run: serde_json::Value = serde_json::from_slice(&dry_run.stdout).unwrap();
    assert_eq!(dry_run["modifiedFiles"], 2, "{dry_run}");
    assert_eq!(dry_run["refusedFiles"], 1, "{dry_run}");

    assert!(!all.status.success(), "a refused file fails the command");
    assert!(text(&all).contains("Members sorted."), "{}", text(&all));
    assert!(text(&all).contains(SHARED_REASON), "{}", text(&all));
    assert_eq!(read("Wrapped.al"), SORTED_WRAPPED);
    assert_eq!(read("Feature.al"), SORTED_FEATURE);
    assert_eq!(read("Shared.al"), UNSORTED_SHARED);
    let again: serde_json::Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(again["changed"], false, "{again}");
}

/// A disposable project with a generated and a French translation file.
struct TranslationProject {
    directory: tempfile::TempDir,
}

const FRENCH_FILE: &str = "Translations/App.single.xlf";
const GENERATED_FILE: &str = "Translations/App.g.xlf";
const GENERATED_HEADER: &str =
    r#"source-language="en-US" target-language="en-US" original="Hello App""#;
/// Single quotes, and a culture and name that differ from the file name and
/// the generated file.
const FRENCH_HEADER: &str =
    "source-language='en-US' target-language = 'fr-FR' original='Retain Me'";
const GENERATED_UNIT: &str =
    r#"<trans-unit id="T1" translate="yes"><source>Hello %1</source></trans-unit>"#;

/// A project with an unsorted file and a path with spaces under `src`, and a
/// file that does not parse in the sibling `examples`.
fn project_with_a_broken_sibling() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    std::fs::copy(test_project_dir().join("app.json"), root.join("app.json")).unwrap();
    std::fs::create_dir_all(root.join("src/Sales Docs")).unwrap();
    std::fs::create_dir_all(root.join("examples")).unwrap();
    std::fs::create_dir_all(root.join("empty")).unwrap();
    std::fs::write(root.join("src/Customer.al"), UNSORTED_WRAPPED).unwrap();
    std::fs::write(
        root.join("src/Sales.al"),
        "codeunit 50130 Sales\n{\n    procedure Run()\n    begin\n    end;\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/Sales Docs/Sales Order.al"),
        "codeunit 50131 \"Sales Order\"\n{\n    procedure Run()\n    begin\n    end;\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("examples/Bad.al"),
        "codeunit 50132 Bad\n{\n    procedure Run(\n    begin\n}\n",
    )
    .unwrap();
    project
}

#[test]
fn conflicting_and_missing_selectors_are_usage_errors_without_a_daemon() {
    let project = project_with_a_broken_sibling();
    let runtime_root = project.path().join(".cli-runtime");
    let before = std::fs::read_to_string(project.path().join("src/Customer.al")).unwrap();
    let cases: &[(&[&str], &str)] = &[
        (&["lint", "src/Customer.al", "--all"], "cannot be used with"),
        (
            &["sort-members", "src/Customer.al", "--all", "--dry-run"],
            "cannot be used with",
        ),
        (
            &["format", "src/Customer.al", "--all"],
            "cannot be used with",
        ),
        (&["fix", "src/Customer.al", "--all"], "cannot be used with"),
        (
            &["metrics", "src/Customer.al", "--all"],
            "cannot be used with",
        ),
        (&["lint"], "required arguments"),
        (&["format"], "required arguments"),
        (&["sort-members"], "required arguments"),
        (&["sort-members", "--dry-run"], "required arguments"),
        (&["fix"], "required arguments"),
        (&["metrics"], "required arguments"),
    ];
    for (args, needle) in cases {
        let output = run_al_in_with_runtime(project.path(), args, Some(&runtime_root));
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains(needle), "{args:?}: {stderr}");

        let mut json_args = vec!["--compact"];
        json_args.extend_from_slice(args);
        let output = run_al_in_with_runtime(project.path(), &json_args, Some(&runtime_root));
        assert_eq!(output.status.code(), Some(2), "{json_args:?}");
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            value["error"].as_str().unwrap().contains(needle),
            "{json_args:?}: {value}"
        );
    }
    assert!(
        !runtime_root.exists(),
        "a usage error started the daemon or wrote state"
    );
    assert_eq!(
        std::fs::read_to_string(project.path().join("src/Customer.al")).unwrap(),
        before
    );
}

#[test]
fn lint_of_a_directory_covers_its_subtree() {
    let project = project_with_a_broken_sibling();
    let run = |args: &[&str]| {
        let output = run_al_in(project.path(), args);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output, text)
    };
    let files = |args: &[&str]| -> BTreeSet<String> {
        let (output, text) = run(args);
        let value: serde_json::Value =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{args:?}: {text}"));
        value
            .as_array()
            .unwrap_or_else(|| panic!("{args:?}: {value}"))
            .iter()
            .map(|row| {
                let path = std::path::Path::new(row["file"].as_str().unwrap());
                path.file_name().unwrap().to_string_lossy().into_owned()
            })
            .collect()
    };
    let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();

    let src = files(&["--json", "lint", "src"]);
    let nested = files(&["--json", "lint", "src/Sales Docs"]);
    // The editor splits a path with spaces over two arguments.
    let split = files(&["--json", "lint", "src/Sales", "Docs"]);
    let all = files(&["--json", "lint", "--all"]);
    let (_, text) = run(&["lint", "src"]);
    let (spaced, spaced_text) = run(&["lint", "src/Sales Docs/Sales Order.al"]);
    let (broken, broken_text) = run(&["lint", "examples"]);
    let (empty, empty_text) = run(&["lint", "empty"]);
    let mut refused = Vec::new();
    for command in ["format", "sort-members", "fix"] {
        refused.push((command, run(&[command, "src"])));
    }
    let _ = run(&["daemon-shutdown"]);

    let expected: BTreeSet<String> = names(&["Customer.al", "Sales.al", "Sales Order.al"]);
    assert_eq!(src, expected);
    assert_eq!(nested, names(&["Sales Order.al"]));
    assert_eq!(split, nested);
    assert!(all.contains("Bad.al"), "{all:?}");
    assert!(text.contains("across 3 files"), "{text}");
    assert!(!text.contains("Bad.al"), "{text}");
    assert!(
        !spaced_text.contains("cannot resolve"),
        "{:?}: {spaced_text}",
        spaced.status
    );
    assert!(!broken.status.success(), "{broken_text}");
    assert!(broken_text.contains("Bad.al"), "{broken_text}");
    assert!(!empty.status.success(), "{empty_text}");
    assert!(empty_text.contains("no AL source file"), "{empty_text}");
    for (command, (output, text)) in refused {
        assert!(!output.status.success(), "{command}: {text}");
        assert!(
            text.contains("is a directory") && text.contains("--all"),
            "{command}: {text}"
        );
    }
}

/// Every example the help of a file or project command prints is run as it
/// stands.
#[test]
fn the_help_examples_of_the_file_commands_run() {
    let project = project_with_a_broken_sibling();
    std::fs::remove_dir_all(project.path().join("examples")).unwrap();
    let mut ran = 0;
    for command in ["lint", "format", "fix", "metrics", "sort-members"] {
        let help = run_al_in(project.path(), &[command, "--help"]);
        let help = String::from_utf8(help.stdout).unwrap();
        let examples: Vec<&str> = help
            .lines()
            .filter_map(|line| line.strip_prefix("  al-explorer "))
            .collect();
        assert!(!examples.is_empty(), "{command} has no examples: {help}");
        for example in examples {
            let args: Vec<&str> = example.split_whitespace().collect();
            let output = run_al_in(project.path(), &args);
            let stderr = String::from_utf8_lossy(&output.stderr);
            // 1 is a finding, as in `lint` and `format --check`.
            assert!(
                matches!(output.status.code(), Some(0 | 1)) && !stderr.contains("rror:"),
                "{example}: {:?} {stderr}",
                output.status
            );
            ran += 1;
        }
    }
    let _ = run_al_in(project.path(), &["daemon-shutdown"]);
    assert!(ran >= 15, "{ran} examples");
}

fn translation_file(header: &str, units: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<xliff version=\"1.2\" xmlns=\"urn:oasis:names:tc:xliff:document:1.2\">\n  <file datatype=\"xml\" {header}>\n    <body>\n      <group id=\"body\">{units}</group>\n    </body>\n  </file>\n</xliff>\n"
    )
}

impl TranslationProject {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("create translation project");
        std::fs::copy(
            test_project_dir().join("app.json"),
            directory.path().join("app.json"),
        )
        .expect("copy app.json");
        std::fs::create_dir(directory.path().join("Translations")).unwrap();
        Self { directory }
    }

    /// Refresh `french` from `generated` and return whether the command
    /// succeeded, its output and the French file afterwards.
    fn refresh(&self, generated: &str, french: &str) -> (bool, String, String) {
        let path = self.directory.path().join(FRENCH_FILE);
        std::fs::write(self.directory.path().join(GENERATED_FILE), generated).unwrap();
        std::fs::write(&path, french).unwrap();
        let output = run_al_in(
            self.directory.path(),
            &[
                "--compact",
                "xlf",
                "refresh",
                FRENCH_FILE,
                "--generated",
                GENERATED_FILE,
            ],
        );
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let after = std::fs::read_to_string(&path).unwrap();
        (output.status.success(), text, after)
    }
}

impl Drop for TranslationProject {
    fn drop(&mut self) {
        let _ = run_al_in(self.directory.path(), &["daemon-shutdown"]);
    }
}

#[test]
fn xlf_refresh_keeps_what_the_translator_wrote() {
    let project = TranslationProject::new();
    let french = translation_file(
        FRENCH_HEADER,
        r#"<trans-unit id="T1" approved="yes"><source>Hello %1</source><target state="final">Bonjour <x id="1" equiv-text="%1"/></target><note from="Translator">Keep Bonjour</note></trans-unit>"#,
    );
    let generated = translation_file(GENERATED_HEADER, GENERATED_UNIT);
    let (success, output, after) = project.refresh(&generated, &french);
    assert!(success, "{output}");
    assert!(output.contains(r#""preserved":1"#), "{output}");
    assert_eq!(after, french);
}

#[test]
fn xlf_refresh_refuses_ambiguous_files_and_writes_nothing() {
    let project = TranslationProject::new();
    let unit = r#"<trans-unit id="T1"><source>Hello %1</source><target state="translated">Bonjour</target></trans-unit>"#;
    let generated = translation_file(GENERATED_HEADER, GENERATED_UNIT);
    let french = translation_file(FRENCH_HEADER, unit);
    let unrelated = "<unrelated/>\n".to_string();
    let without_source = generated.replace("<source>Hello %1</source>", "");
    let twice = translation_file(FRENCH_HEADER, &unit.repeat(2));
    let unclosed = french.replace("</target>", "");
    let results: Vec<_> = [
        (&generated, &twice, "duplicate-unit-id"),
        (&generated, &unrelated, "not-xliff"),
        (&unrelated, &french, "not-xliff"),
        (&without_source, &french, "missing-source"),
        (&generated, &unclosed, "malformed-xml"),
    ]
    .into_iter()
    .map(|(generated, french, code)| {
        let (success, output, after) = project.refresh(generated, french);
        (
            code,
            !success && output.contains(code),
            &after == french,
            output,
        )
    })
    .collect();
    assert!(
        results
            .iter()
            .all(|(_, refused, intact, _)| *refused && *intact),
        "{results:#?}"
    );

    let empty = translation_file(FRENCH_HEADER, "");
    let (success, output, after) = project.refresh(&translation_file(GENERATED_HEADER, ""), &empty);
    assert!(success, "{output}");
    assert_eq!(after, empty);
}

#[test]
fn xlf_refresh_keeps_the_header_mode_and_state_through_a_removal() {
    let project = TranslationProject::new();
    let path = project.directory.path().join(FRENCH_FILE);
    let generated = translation_file(GENERATED_HEADER, GENERATED_UNIT);
    let without = translation_file(GENERATED_HEADER, "");
    std::fs::write(&path, "").unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    for state in ["translated", "needs-review-l10n", "final"] {
        let french = translation_file(
            FRENCH_HEADER,
            &format!(
                r#"<trans-unit id="T1"><source>Hello %1</source><target state="{state}">Bonjour</target></trans-unit>"#
            ),
        );
        let (success, output, removed) = project.refresh(&without, &french);
        assert!(success, "{output}");
        assert_ne!(removed, french, "the removal is marked");
        let kept = [FRENCH_HEADER.to_string(), format!("state=\"{state}\"")];
        assert!(kept.iter().all(|text| removed.contains(text)), "{removed}");
        let (success, output, restored) = project.refresh(&generated, &removed);
        assert!(success, "{output}");
        assert_eq!(restored, french);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o644);
        }
    }
}

fn help_commands() -> BTreeSet<String> {
    let output = Command::new(al_explorer_binary())
        .arg("--help")
        .output()
        .expect("run al-explorer --help");
    assert!(
        output.status.success(),
        "top-level help failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let help = String::from_utf8(output.stdout).expect("CLI help is UTF-8");
    let mut in_commands = false;
    let mut commands = BTreeSet::new();
    for line in help.lines() {
        match line.trim() {
            "Commands:" => {
                in_commands = true;
                continue;
            }
            "Options:" if in_commands => break,
            _ => {}
        }
        if in_commands && line.starts_with("  ") {
            if let Some(command) = line.split_whitespace().next() {
                if command != "help" {
                    commands.insert(command.to_string());
                }
            }
        }
    }
    commands
}

/// Drive every advertised top-level command past Clap and into its production
/// handler. Commands that need BC or deliberately act as quality gates may
/// return failure/temporary-failure, but every path must return exactly one
/// structured JSON value and must not panic, hang, or fall through to help.
///
/// Mutating commands run only in an isolated copy of the bundled AL project.
#[test]
fn every_top_level_command_has_a_structured_black_box_path() {
    let project = isolated_test_project();
    let runtime_root = project.path().join(".cli-runtime");
    std::fs::write(
        project.path().join("stack.txt"),
        r#""Hello World"(Codeunit 50100).DoSomething line 2"#,
    )
    .unwrap();
    let cases: &[&[&str]] = &[
        &["setup"],
        &["doctor"],
        &["download-symbols", "--source", "definitely-invalid"],
        &["search", "Hello"],
        &["object", "codeunit", "Hello World"],
        &["by-id", "codeunit", "50100"],
        &["source", "Hello World", "--kind", "codeunit"],
        &["location", "Hello World", "--kind", "codeunit"],
        &["events", "On"],
        &["subscribers", "OnSomething"],
        &[
            "event-source",
            "--file",
            "src/CodeunitWithEvents.al",
            "--line",
            "1",
        ],
        &["composed", "codeunit", "Hello World"],
        &["packages"],
        &["deps"],
        &["compile"],
        &["pack-native", "--out", "output/cli-smoke.app"],
        &["pack-compiled", "--out", "output/cli-smoke.compiled.app"],
        &["lint", "src/HelloWorld.al"],
        &["format", "src/HelloWorld.al", "--check"],
        &["symbols", "src/HelloWorld.al"],
        &["hover", "src/HelloWorld.al", "1", "1"],
        &["definition", "src/HelloWorld.al", "1", "1"],
        &["references", "src/HelloWorld.al", "1", "1"],
        &["stack", "stack.txt"],
        &["field-journey", "src/WorkOrderStaging.Table.al", "13", "18"],
        &["signature", "src/HelloWorld.al", "1", "1"],
        &["clear-cache"],
        &["completions", "src/HelloWorld.al", "1", "1"],
        &[
            "rename",
            "src/HelloWorld.al",
            "1",
            "1",
            "Renamed",
            "--dry-run",
        ],
        &["rules"],
        &["error-codes"],
        &["builtins"],
        &["generate-completions", "bash"],
        &["version"],
        &["folding", "src/HelloWorld.al"],
        &["tokens", "src/HelloWorld.al"],
        &["parse", "src/HelloWorld.al"],
        &["metrics", "src/HelloWorld.al"],
        &["sql-scan"],
        &["hints", "src/HelloWorld.al"],
        &["fix", "src/HelloWorld.al", "--dry-run"],
        &["permissions"],
        &["package"],
        &[
            "new",
            "generated-project",
            "--name",
            "Generated",
            "--publisher",
            "Smoke",
        ],
        &["init-debug"],
        &["diag"],
        &["authenticate", "status"],
        &["trace", "OnSomething"],
        &["intercept"],
        &["entrypoints"],
        &["graph"],
        &["insight-stats"],
        &["dead-code"],
        &["impact", "Hello World"],
        &["suggest-event", "--object", "Hello World"],
        &["debug", "stop"],
        // A missing zip gives the structured failure path without a server and
        // without reading the user's snapshot session store.
        &["snapshot", "show", "missing.zip"],
        &["profile", "analyze", "missing.alcpuprofile"],
        &["xlf", "generate"],
        &["add-application-area", "--dry-run"],
        &["add-tooltips", "--from-table", "Customer", "--dry-run"],
        &["add-data-classification", "--dry-run"],
        &["tests"],
        &[
            "test-run",
            "50110",
            "--name",
            "Pure Logic Test",
            "--method",
            "TestAddition",
        ],
        &["test-coverage"],
        &[
            "test-mutate",
            "--timeout-ms",
            "10000",
            "--files",
            "src/PureLogicTest.Codeunit.al",
        ],
        &["test-affected", "src/PureLogicTest.Codeunit.al"],
        &["test-classify"],
        &["test-snapshot", "validate", "missing.snap.json"],
        &["test-results"],
        &["test-run-all", "--filter", "Test*"],
        &[
            "generate",
            "page",
            "--id",
            "50999",
            "--name",
            "Generated Page",
            "--table",
            "Customer",
        ],
        &["obsolete"],
        // No .app files in the fixture: the structured "could not read" path.
        &["package-diff", "old.app", "new.app"],
        &["audit-data"],
        &["permission-audit"],
        &["deps-graph"],
        &["breaking"],
        &["arch-lint"],
        &["native-check"],
        &["free-ids", "--kind", "table"],
        // The temporary project has no launch configuration, so this exercises
        // the structured failure path without contacting a server.
        &["publish"],
        &["duplicates"],
        &["upgrade"],
        &["profiler-hints", "Hello World.DoSomething"],
        &["sort-members", "src/HelloWorld.al", "--dry-run"],
        &["organize-files", "--dry-run"],
        // `--show` reports the trust state without recording anything, so the
        // catalog is covered without writing to the user's config directory.
        &["trust", "--show"],
        // Keep shutdown last: subsequent commands would otherwise spawn a new
        // daemon and leave it alive while the temporary project is removed.
        &["daemon-shutdown"],
    ];

    let covered = cases
        .iter()
        .map(|args| args[0].to_string())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        covered,
        help_commands(),
        "the executable command catalog changed without an end-to-end JSON path"
    );

    for args in cases {
        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(args);
        let output = run_al_in_with_runtime(project.path(), &json_args, Some(&runtime_root));
        let code = output.status.code();
        assert!(
            matches!(code, Some(0 | 1 | 75)),
            "`al-explorer {}` returned unexpected status {code:?}\nstdout:\n{}\nstderr:\n{}",
            json_args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        let value: serde_json::Value =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
                panic!(
                    "`al-explorer {}` did not return exactly one JSON value: {error}\nstdout:\n{}\nstderr:\n{}",
                    json_args.join(" "),
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                )
            });
        // `null` is the intentional JSON representation for queries such as a
        // hover at a position with no symbol. Parsing the complete stdout is
        // the contract here; an empty stream or mixed human/JSON output fails
        // above.
        if args[0] == "stack" {
            assert_eq!(value[0]["status"], "declaration");
            assert_eq!(value[0]["member"], "DoSomething");
        }
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains("panicked"),
            "`al-explorer {}` panicked:\n{}",
            json_args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
