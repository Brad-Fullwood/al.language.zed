//! The shell scripts under `editor-e2e`, run with stub programs, a home folder
//! that is empty and no editor or container.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BUILD_HASH: &str = "0123456789ab";

fn scripts() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("editor-e2e")
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn program(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/usr/bin/env bash\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A user with nothing but the system programs, and stub binaries that carry
/// the build hash `journey.sh` checks.
struct Machine {
    root: tempfile::TempDir,
}

impl Machine {
    fn new() -> Self {
        let machine = Self {
            root: tempfile::tempdir().unwrap(),
        };
        fs::create_dir_all(machine.path("home")).unwrap();
        fs::create_dir_all(machine.path("bin")).unwrap();
        program(
            &machine.path("target/debug/al-explorer"),
            &format!(
                "# {BUILD_HASH}\n[[ $1 == doctor ]] && cat \"$STUB_DOCTOR\" 2>/dev/null\nexit 0"
            ),
        );
        program(
            &machine.path("target/debug/al-lsp"),
            &format!("echo 'al-lsp 0.0.0 {BUILD_HASH}'"),
        );
        machine
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.path().join(relative)
    }

    fn bash(&self) -> Command {
        let mut command = Command::new("bash");
        command
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("bin").display()),
            )
            .env("HOME", self.path("home"))
            .env("LC_ALL", "C.UTF-8")
            .env("JOURNEY_HEAD_HASH", BUILD_HASH)
            .env("JOURNEY_TARGET_DIR", self.path("target"))
            .env("STUB_DOCTOR", self.path("doctor.json"))
            .current_dir(self.root.path());
        command
    }

    fn journey(&self, args: &[&str]) -> Output {
        self.bash()
            .arg(scripts().join("journey.sh"))
            .args(["--no-build", "--offline"])
            .args(args)
            .output()
            .unwrap()
    }

    /// Runs `body` with the helpers and one stage file loaded, as `journey.sh` does.
    fn in_stage(&self, stage: &str, body: &str) -> Output {
        let out = self.path("out");
        fs::create_dir_all(&out).unwrap();
        self.bash()
            .env("ROOT", self.path("checkout"))
            .env("OUT", &out)
            .env("PROJ", self.path("out/proj"))
            .env("TARGET_DIR", self.path("target"))
            .env("ALX", self.path("target/debug/al-explorer"))
            .env("ALLSP", self.path("target/debug/al-lsp"))
            .arg("-c")
            .arg(format!(
                "source '{0}/journey/lib.sh'; source '{0}/journey/{stage}'; {body}",
                scripts().display()
            ))
            .output()
            .unwrap()
    }

    /// A project with a package and a stub that fills the source index store.
    fn with_source_index_stubs(self) -> Self {
        fs::create_dir_all(self.path("checkout")).unwrap();
        fs::create_dir_all(self.path("out/proj/src")).unwrap();
        fs::create_dir_all(self.path("out/proj/.alpackages")).unwrap();
        fs::write(self.path("out/proj/.alpackages/A.app"), "a").unwrap();
        program(&self.path("bin/cargo"), "exit 0");
        program(
            &self.path("target/debug/journey-lsp"),
            "mkdir -p \"$XDG_DATA_HOME/al-lsp/source-index\" && touch \"$XDG_DATA_HOME/al-lsp/source-index/a.summary\"",
        );
        self
    }

    fn prime(&self, cache: &Path) -> Output {
        self.in_stage(
            "stage03-zed.sh",
            &format!(
                "JOURNEY_DATA_HOME='{}'; s34_prime_source_index",
                cache.display()
            ),
        )
    }

    /// `STATUS note` that stage 10 gives a command's output.
    fn verdict(&self, expect: &str, exit: i32, stdout: &str, stderr: &str) -> String {
        let folder = self.path("out/10");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("row.log"), format!("$ command\n{stdout}")).unwrap();
        fs::write(folder.join("row.err"), stderr).unwrap();
        let output = self.in_stage(
            "stage10-checklist.sh",
            &format!(
                "s10_check row '{expect}' {exit} daemon-method; echo \"$S10_STATUS $S10_NOTE\""
            ),
        );
        text(&output).trim().to_string()
    }
}

fn children(folder: &Path) -> Vec<PathBuf> {
    let mut found: Vec<_> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    found.sort();
    found
}

#[test]
fn the_source_index_goes_in_its_own_folder_and_neighbours_stay() {
    let machine = Machine::new().with_source_index_stubs();
    let cache = machine.path("cache");
    fs::create_dir_all(&cache).unwrap();
    let sentinel = cache.join("someone-elses-file");
    fs::write(&sentinel, "keep").unwrap();

    let first = machine.prime(&cache);
    assert!(first.status.success(), "{}", text(&first));
    assert_eq!(fs::read_to_string(&sentinel).unwrap(), "keep");
    let made: Vec<_> = children(&cache)
        .into_iter()
        .filter(|path| path != &sentinel)
        .collect();
    assert_eq!(made.len(), 1, "{made:?}");
    assert!(made[0].join(".al-journey").is_file());
    let mode = fs::metadata(&made[0]).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);

    // New packages clear the old store and nothing beside it.
    fs::write(made[0].join("al-lsp/source-index/old.summary"), "old").unwrap();
    fs::write(machine.path("out/proj/.alpackages/B.app"), "bb").unwrap();
    let second = machine.prime(&cache);
    assert!(second.status.success(), "{}", text(&second));
    assert!(!made[0].join("al-lsp/source-index/old.summary").exists());
    assert!(made[0].join("al-lsp/source-index/a.summary").exists());
    assert_eq!(fs::read_to_string(&sentinel).unwrap(), "keep");
}

#[test]
fn a_cache_folder_without_our_marker_is_left_alone() {
    let machine = Machine::new().with_source_index_stubs();
    let cache = machine.path("cache");
    machine.prime(&cache);
    let child = children(&cache).remove(0);

    for marker in [None, Some("al-journey of another checkout\n")] {
        fs::remove_dir_all(&child).unwrap();
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("document"), "keep").unwrap();
        if let Some(marker) = marker {
            fs::write(child.join(".al-journey"), marker).unwrap();
        }
        let output = machine.prime(&cache);
        assert!(!output.status.success(), "{}", text(&output));
        assert_eq!(fs::read_to_string(child.join("document")).unwrap(), "keep");
    }

    // A link to a folder that does carry the marker is not ours to clear either.
    fs::remove_dir_all(&child).unwrap();
    machine.prime(&cache);
    let elsewhere = machine.path("elsewhere");
    fs::rename(&child, &elsewhere).unwrap();
    fs::write(elsewhere.join("document"), "keep").unwrap();
    symlink(&elsewhere, &child).unwrap();
    fs::write(machine.path("out/proj/.alpackages/C.app"), "ccc").unwrap();
    let output = machine.prime(&cache);
    assert!(!output.status.success(), "{}", text(&output));
    assert!(elsewhere.join("document").exists());
}

#[test]
fn an_output_folder_with_other_files_is_refused() {
    let machine = Machine::new();
    let out = machine.path("documents");
    fs::create_dir_all(out.join("01")).unwrap();
    fs::create_dir_all(out.join("proj")).unwrap();
    fs::write(out.join("01/letter"), "keep").unwrap();
    fs::write(out.join("proj/app.json"), "{}").unwrap();

    let output = machine.journey(&["--out", out.to_str().unwrap(), "--stages", "2"]);
    assert_eq!(output.status.code(), Some(2), "{}", text(&output));
    assert_eq!(fs::read_to_string(out.join("01/letter")).unwrap(), "keep");
    assert!(out.join("proj/app.json").exists());
}

#[test]
fn another_user_gets_the_log_and_the_caches_in_folders_of_their_own() {
    let machine = Machine::new();
    let out = machine.path("run");
    let args = ["--out", out.to_str().unwrap(), "--stages", "2"];
    for _ in 0..2 {
        let output = machine.journey(&args);
        let said = text(&output);
        assert!(!said.contains("No such file"), "{said}");
        assert!(out.join("SUMMARY.md").is_file(), "{said}");
        assert!(out.join("journey.log").is_file(), "{said}");
    }

    for file in children(&scripts())
        .into_iter()
        .chain(children(&scripts().join("journey")))
        .filter(|path| path.is_file())
    {
        let source = fs::read_to_string(&file).unwrap();
        for (number, line) in source.lines().enumerate() {
            let personal = line.contains("/home/") && !line.contains("/home/zed");
            assert!(
                !personal && !line.contains("$HOME/Projects"),
                "{}:{}: {line}",
                file.display(),
                number + 1
            );
        }
    }
}

#[test]
fn the_compiler_comes_from_the_toolchain_and_its_absence_is_a_result() {
    let machine = Machine::new();
    let compiler = machine.path("tools/alc.dll");
    let out = machine.path("run");
    let run = || {
        let output = machine.journey(&["--out", out.to_str().unwrap(), "--stages", "2"]);
        let rows = fs::read_to_string(out.join("results.tsv")).unwrap_or_default();
        let row = rows
            .lines()
            .find(|line| line.starts_with("00\tprereq.alc\t"))
            .unwrap_or_else(|| panic!("no compiler row in {rows}\n{}", text(&output)))
            .to_string();
        (row, output.status.code())
    };

    let (row, _) = run();
    assert!(row.contains("\tFAIL\t"), "doctor gave no report: {row}");

    fs::write(
        machine.path("doctor.json"),
        r#"{"toolchain":null,"project":{}}"#,
    )
    .unwrap();
    let (row, exit) = run();
    assert!(row.contains("\tABSENT\t"), "{row}");
    assert_eq!(exit, Some(3), "an incomplete run is not a pass");

    program(&compiler, "exit 0");
    fs::write(
        machine.path("doctor.json"),
        format!(
            r#"{{"toolchain":{{"alc":"{}"}},"project":{{}}}}"#,
            compiler.display()
        ),
    )
    .unwrap();
    let (row, _) = run();
    assert!(row.contains("\tPASS\t"), "{row}");
    assert!(row.contains(compiler.to_str().unwrap()), "{row}");
}

#[test]
fn an_answer_a_refusal_and_a_checked_result_are_different_results() {
    let machine = Machine::new();
    for (expect, exit, stdout, stderr, status) in [
        ("out", 0, "some text", "", "ANSWERED"),
        ("hasre=.", 0, "some text", "", "ANSWERED"),
        ("has=Customer", 0, "table Customer", "", "PASS"),
        ("has=Customer", 0, "table Vendor", "", "FAIL"),
        ("jq=.count > 0", 0, r#"{"count":2}"#, "", "PASS"),
        ("jq=.count > 0", 0, r#"{"count":0}"#, "", "FAIL"),
        ("rcnz", 1, "", "error: not inside the project", "REFUSED"),
        ("rcnz", 0, "done", "", "FAIL"),
        ("rc=0,1", 1, "", "error: no such event", "REFUSED"),
        ("rc=0,1;out", 1, "2 findings", "", "ANSWERED"),
        ("strict", 1, "", "invalid params: missing name", "FAIL"),
        ("loose", 1, "", "invalid params: missing name", "NIGGLE"),
        ("nosession", 1, "", "No active debug session", "REFUSED"),
    ] {
        let verdict = machine.verdict(expect, exit, stdout, stderr);
        assert!(
            verdict.starts_with(&format!("{status} ")) || verdict == status,
            "{expect} with exit {exit}: {verdict}, expected {status}"
        );
    }
}

/// Each catalogue row names content only a semantic build knows.
#[test]
fn the_catalogue_rows_check_content_in_a_semantic_run() {
    let machine = Machine::new();
    let rows = fs::read_to_string(scripts().join("journey/checklist-runs.tsv")).unwrap();
    let expect = |id: &str| {
        rows.lines()
            .map(|line| line.split('\t').collect::<Vec<_>>())
            .find(|columns| columns[0] == id)
            .map(|columns| columns[5].replace('\'', "'\\''"))
            .unwrap()
    };
    let cases = [
        (
            "cli.builtins",
            "RecordRefClass (80 methods)\n\n254 builtin types",
            "3 builtin types",
        ),
        (
            "cli.error-codes",
            "AL0132: '{0}' does not contain a definition for '{1}'\n\n917 error codes",
            "AL0001: something\n\n917 error codes",
        ),
        (
            "daemon-method.builtinTypes",
            r#"[{"name":"RecordRefClass","methods":[{"name":"Open"}]}]"#,
            "[]",
        ),
    ];
    for (id, good, bad) in cases {
        let expect = expect(id);
        assert!(expect.contains("semantic"), "{id}: {expect}");
        let good = machine.verdict(&expect, 0, good, "");
        assert!(good.starts_with("PASS"), "{id}: {good}");
        let bad = machine.verdict(&expect, 0, bad, "");
        assert!(bad.starts_with("FAIL"), "{id}: {bad}");
    }

    let row = "s10_run_row cli.builtins cli builtins doc builtins 'semantic;out' n";
    let without = text(&machine.in_stage("stage10-checklist.sh", row));
    assert!(without.starts_with("ABSENT"), "{without}");
}

#[test]
fn the_checklist_generator_asks_for_its_input() {
    let output = Machine::new()
        .bash()
        .arg("-c")
        .arg(format!(
            "python3 '{}/journey/gen-checklist-runs.py'",
            scripts().display()
        ))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", text(&output));
    assert!(text(&output).contains("Usage:"), "{}", text(&output));
}
