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

/// The arguments stage 3 gives `drive.sh`, with `extra` set before the boot.
fn stage_three_drive_args(extra: &str) -> String {
    let machine = Machine::new().with_source_index_stubs();
    let args = machine.path("drive-args.txt");
    program(
        &machine.path("checkout/crates/al-test-harness/editor-e2e/drive.sh"),
        &format!("printf '%s\\n' \"$@\" > '{}'", args.display()),
    );
    program(&machine.path("dotnet/dotnet"), "exit 0");
    fs::create_dir_all(machine.path("alc")).unwrap();
    fs::write(machine.path("alc/alc.dll"), "").unwrap();
    fs::write(machine.path("out/proj/app.json"), "{}").unwrap();
    let output = machine.in_stage(
        "stage03-zed.sh",
        &format!(
            "JOURNEY_DATA_HOME='{}'; {extra}; s34_boot",
            machine.path("cache").display()
        ),
    );
    assert!(output.status.success(), "{}", text(&output));
    fs::read_to_string(args)
        .unwrap()
        .replace(&machine.path("").display().to_string(), "")
}

#[test]
fn zed_gets_the_compiler_and_the_symbols_when_the_host_names_them() {
    let toolchain =
        "export DOTNET_ROOT=\"$PWD/dotnet\" AL_TOOL_PATH=\"$PWD/alc\" JOURNEY_PREBUILT=1";
    let args = stage_three_drive_args(toolchain);
    assert!(
        args.contains("--toolchain\n--symbols\nout/proj/.alpackages\n"),
        "{args}"
    );
    assert!(args.lines().any(|line| line == "--prebuilt"), "{args}");

    let plain = stage_three_drive_args("unset DOTNET_ROOT AL_TOOL_PATH JOURNEY_PREBUILT");
    assert!(!plain.contains("--toolchain"), "{plain}");
    assert!(!plain.contains("--prebuilt"), "{plain}");
    let no_compiler =
        stage_three_drive_args("export DOTNET_ROOT=\"$PWD/dotnet\" AL_TOOL_PATH=\"$PWD\"");
    assert!(!no_compiler.contains("--toolchain"), "{no_compiler}");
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

/// A checkout with the `editor-e2e` scripts, whose builds do nothing and whose
/// container is a shell script.
struct Editors {
    machine: Machine,
}

const SHOWN_TEXT: &str = "procedure Post(Amount: Decimal)";

impl Editors {
    fn new() -> Self {
        let machine = Machine::new();
        let checkout = machine.path("checkout");
        for folder in ["scripts", "tree-sitter-al", "crates/al-test-harness"] {
            fs::create_dir_all(checkout.join(folder)).unwrap();
        }
        let copied = Command::new("cp")
            .arg("-r")
            .arg(scripts())
            .arg(checkout.join("crates/al-test-harness/editor-e2e"))
            .status()
            .unwrap();
        assert!(copied.success());
        let source = checkout.join("crates/al-test-harness/data/test_al_project/src");
        fs::create_dir_all(&source).unwrap();
        fs::write(
            source.join("HelloWorld.al"),
            format!("codeunit 50100 \"Hello World\"\n{{\n    {SHOWN_TEXT}\n}}\n"),
        )
        .unwrap();
        program(
            &checkout.join("scripts/check-zed-wasm-component.sh"),
            r#"echo "validated $1"; test -s "$1""#,
        );
        program(&checkout.join("target/debug/al-lsp"), "exit 0");
        program(&checkout.join("target/debug/gen-zed-index"), "echo '{}'");
        fs::create_dir_all(checkout.join("grammars")).unwrap();
        fs::write(checkout.join("grammars/al.wasm"), "host grammar").unwrap();
        fs::write(checkout.join("extension.wasm"), "host extension").unwrap();
        program(
            &machine.path("bin/cargo"),
            "mkdir -p target/wasm32-wasip2/release; echo x > target/wasm32-wasip2/release/zed_al.wasm",
        );
        program(&machine.path("bin/rustup"), "exit 0");
        program(
            &machine.path("bin/tree-sitter"),
            r#"echo wasm > "${@: -1}""#,
        );
        Self { machine }
    }

    /// The container: a run where both editors show the file, then `change`.
    fn drive(&self, args: &[&str], change: &str) -> Output {
        program(
            &self.machine.path("bin/podman"),
            &format!(
                r#"[[ $1 == run ]] || exit 0
for a in "$@"; do
  case "$a" in
    *:/out:rw) O=${{a%:/out:rw}} ;;
    *:/opt/al-bin:ro) bin=${{a%:/opt/al-bin:ro}} ;;
    *:/opt/extension.wasm:ro) component=${{a%:/opt/extension.wasm:ro}} ;;
    *:/opt/al.wasm:ro) grammar=${{a%:/opt/al.wasm:ro}} ;;
  esac
done
if [[ -n ${{bin:-}} ]]; then
  sha256sum "$bin/al-lsp" "$component" "$grammar" > "$O/zed.sha256"
fi
for f in zed vscode compare; do echo "new $f" > "$O/$f.png"; done
for f in zed vscode; do
  echo '{SHOWN_TEXT}' > "$O/$f.txt"
  printf 'active_file=src/HelloWorld.al\npackages=5 abc\nsymbols=loaded\n' > "$O/$f.state"
done
sed -i 's,src/,,' "$O/zed.state"
procs=1
rc=0
{change}
echo "SHOT: /out/vscode.png (1 bytes)"
echo "AL_LSP_PROCS: $procs stdio server(s) running"
echo "AL_LSP_DEV: $procs stdio server(s) from dev/"
[[ -f $O/compare.png ]] && echo "COMPARE: /out/compare.png (1 bytes)"
exit $rc"#
            ),
        );
        self.machine
            .bash()
            .arg(
                self.machine
                    .path("checkout/crates/al-test-harness/editor-e2e/drive.sh"),
            )
            .args(args)
            .arg("--out")
            .arg(self.machine.path("shots/result.png"))
            .output()
            .unwrap()
    }

    fn compare(&self, change: &str) -> Output {
        self.drive(&["--compare"], change)
    }

    fn shot(&self, name: &str) -> PathBuf {
        self.machine.path("shots").join(name)
    }
}

/// A failed run with `reason` whose two verdicts are as given.
#[track_caller]
fn assert_fails(output: &Output, picture: &str, behaviour: &str, reason: &str) {
    let said = text(output);
    assert_eq!(output.status.code(), Some(1), "{said}");
    for expected in [
        format!("PICTURE: {picture}"),
        format!("BEHAVIOUR: {behaviour}"),
        reason.to_owned(),
    ] {
        assert!(said.contains(&expected), "no `{expected}` in:\n{said}");
    }
}

#[test]
fn stopping_the_editor_reaps_its_compositor_and_preserves_the_exit_status() {
    let machine = Machine::new();
    let runtime = machine.path("runtime");
    fs::create_dir(&runtime).unwrap();
    let output = machine
        .bash()
        .env("XDG_RUNTIME_DIR", &runtime)
        .arg("-c")
        .arg(
            r#"
set -euo pipefail
source "$1"
cage() {
    [[ $1 == -- ]] || exit 2
    shift
    "$@" || exit 3
    exit "$result"
}
for result in 0 7; do
    # Stop immediately, even before the launcher can read the pipe.
    start_cage sleep 10
    status=0
    stop_cage || status=$?
    [[ $status == "$result" ]]
    ! kill -0 "$CAGE_PID" 2>/dev/null
done
"#,
        )
        .arg("bash")
        .arg(scripts().join("container/frame.sh"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    assert!(children(&runtime).is_empty());
}

#[test]
fn trust_waits_for_the_dialog_and_does_not_type_into_the_editor() {
    let machine = Machine::new();
    let output = machine
        .bash()
        .arg("-c")
        .arg(
            r#"
set -euo pipefail
source "$1"
grim() { echo frame; }
tesseract() {
    cat >/dev/null
    case $frame in
        0) return 1 ;;                         # compositor starting
        1) echo 'Restricted Mode' ;;            # partial paint
        2|5) echo 'Restricted Mode  Trust and Continue Enter' ;;
        *) echo 'codeunit 50100 "Hello"' ;;     # editor ready, server starting
    esac
}
pgrep() { (( frame >= 12 )); }
wtype() { echo "$frame: $*" ; }
sleep() { (( frame += $1 )); }
frame=0
wait_for_zed_lsp
wait_for_zed_lsp  # already trusted
"#,
        )
        .arg("bash")
        .arg(scripts().join("container/frame.sh"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(text(&output), "2: -s 200 -k Return\n5: -s 200 -k Return\n");
}

#[test]
fn a_failed_or_missing_editor_interaction_cannot_pass_on_a_good_frame() {
    let editors = Editors::new();
    let args = ["--keys", "false"];
    assert_fails(
        &editors.drive(&args, r#"echo 7 > "$O/zed.keys-status"; rc=7"#),
        "PASS",
        "FAIL",
        "interaction exited with code 7",
    );
    assert_fails(
        &editors.drive(&args, ""),
        "PASS",
        "FAIL",
        "did not report the interaction result",
    );
    let output = editors.drive(&["--keys", "true"], r#"echo 0 > "$O/zed.keys-status""#);
    assert!(output.status.success(), "{}", text(&output));
    assert_fails(
        &editors.drive(&args, r#"echo 0 > "$O/zed.keys-status"; rc=8"#),
        "FAIL",
        "PASS",
        "container ended with exit code 8",
    );
}

#[test]
fn a_good_frame_cannot_hide_a_stale_or_missing_build() {
    let editors = Editors::new();
    for change in [
        r#"rm "$O/zed.sha256""#,
        r#"sed -i '1s/^/wrong/' "$O/zed.sha256""#,
        r#"sed -i '2s/^/wrong/' "$O/zed.sha256""#,
        r#"sed -i '3d' "$O/zed.sha256""#,
    ] {
        assert_fails(
            &editors.drive(&["--prebuilt"], change),
            "PASS",
            "FAIL",
            "did not report the selected al-lsp, extension and grammar hashes",
        );
    }
}

#[test]
fn the_component_under_test_is_validated_and_mounted_without_touching_the_host_install() {
    let editors = Editors::new();
    let checkout = editors.machine.path("checkout");
    let wasm = editors.machine.path("separate component.wasm");
    fs::write(&wasm, "isolated extension").unwrap();
    let args = ["--prebuilt", "--extension-wasm", wasm.to_str().unwrap()];
    let print_args = r#"printf 'PODMAN_ARG %s\n' "$@""#;
    for (flags, component, grammar) in [
        (
            args.as_slice(),
            wasm.clone(),
            checkout.join("grammars/al.wasm"),
        ),
        (
            &[][..],
            checkout.join("target/wasm32-wasip2/release/zed_al.wasm"),
            checkout.join("target/editor-e2e/al.wasm"),
        ),
    ] {
        let output = editors.drive(flags, print_args);
        let said = text(&output);
        assert!(output.status.success(), "{said}");
        for expected in [
            format!("validated {}", component.display()),
            format!("PODMAN_ARG {}:/opt/extension.wasm:ro", component.display()),
            format!("PODMAN_ARG {}:/opt/al.wasm:ro", grammar.display()),
        ] {
            assert!(said.contains(&expected), "missing {expected} in {said}");
        }
        assert_eq!(
            fs::read(checkout.join("extension.wasm")).unwrap(),
            b"host extension"
        );
        assert_eq!(
            fs::read(checkout.join("grammars/al.wasm")).unwrap(),
            b"host grammar"
        );
    }
    fs::write(&wasm, "").unwrap();
    let output = editors.drive(&args, print_args);
    assert!(!output.status.success(), "{}", text(&output));
    assert!(!text(&output).contains("PODMAN_ARG"));
}

#[test]
fn a_comparison_passes_when_both_editors_show_the_file() {
    let editors = Editors::new();
    let output = editors.compare("");
    let said = text(&output);
    assert!(output.status.success(), "{said}");
    assert!(said.contains("PICTURE: PASS"), "{said}");
    assert!(said.contains("BEHAVIOUR: PASS"), "{said}");
    for name in ["result.png", "zed.png", "vscode.png"] {
        assert!(editors.shot(name).exists(), "{name}: {said}");
    }
    assert!(!editors.shot("result.failed.png").exists(), "{said}");
}

#[test]
fn env_passes_a_variable_name_to_the_container_and_refuses_an_assignment() {
    let editors = Editors::new();
    let output = editors.compare(r#"printf 'PODMAN_ARG %s\n' "$@""#);
    let said = text(&output);
    assert!(!said.contains("PODMAN_ARG BC_ACCESS_TOKEN"), "{said}");

    let output = editors.drive(
        &["--compare", "--env", "BC_ACCESS_TOKEN"],
        r#"printf 'PODMAN_ARG %s\n' "$@""#,
    );
    let said = text(&output);
    assert!(output.status.success(), "{said}");
    assert!(
        said.contains("PODMAN_ARG -e\nPODMAN_ARG BC_ACCESS_TOKEN\n"),
        "{said}"
    );

    let output = editors.drive(&["--compare", "--env", "BC_ACCESS_TOKEN=x"], "");
    let said = text(&output);
    assert_eq!(output.status.code(), Some(2), "{said}");
    assert!(said.contains("--env takes a variable name"), "{said}");
    assert!(!said.contains("PICTURE:"), "{said}");
}

#[test]
fn a_picture_of_an_earlier_run_does_not_pass() {
    let editors = Editors::new();
    fs::create_dir_all(editors.shot("")).unwrap();
    fs::write(editors.shot("result.png"), "old").unwrap();
    let output = editors.drive(&["--vscode"], "rm \"$O/vscode.png\"");
    assert_fails(&output, "FAIL", "PASS", "no vscode.png from this run");
    assert!(!editors.shot("result.png").exists());

    fs::write(editors.shot("zed.png"), "old").unwrap();
    let output = editors.compare("rm \"$O/zed.png\"");
    assert_fails(&output, "FAIL", "PASS", "no zed.png from this run");
    assert!(!editors.shot("zed.png").exists());
}

#[test]
fn a_container_that_fails_after_the_picture_fails_the_run() {
    let editors = Editors::new();
    let output = editors.compare("rc=3");
    assert_fails(&output, "FAIL", "PASS", "exit code 3");
    for name in ["result.failed.png", "zed.failed.png", "vscode.failed.png"] {
        assert!(editors.shot(name).exists(), "{name}: {}", text(&output));
    }
    let log = fs::read_to_string(editors.shot("result.failed.log")).unwrap();
    assert!(log.contains("COMPARE:"), "{log}");
    assert!(!editors.shot("result.png").exists());
}

#[test]
fn more_than_one_language_server_fails_the_run() {
    let editors = Editors::new();
    for (mode, count) in [
        ("--compare", "2"),
        ("--compare", "10"),
        ("", "2"),
        ("", "10"),
    ] {
        let args: &[&str] = if mode.is_empty() { &[] } else { &[mode] };
        let output = editors.drive(args, &format!("procs={count}"));
        assert_fails(
            &output,
            "PASS",
            "FAIL",
            &format!("{count} al-lsp servers run inside Zed"),
        );
    }
}

#[test]
fn another_tab_or_a_dialog_in_front_fails_the_run() {
    let editors = Editors::new();
    let news = "sed -i 's/^active_file=.*/active_file=tab Home/' \"$O/vscode.state\"";
    assert_fails(
        &editors.compare(news),
        "PASS",
        "FAIL",
        "the active tab in vscode is 'tab Home'",
    );
    assert!(editors.shot("vscode.failed.png").exists());
    assert_fails(
        &editors.compare("echo 'Welcome to VS Code' > \"$O/vscode.txt\""),
        "PASS",
        "FAIL",
        "no known line of src/HelloWorld.al is readable",
    );
}

#[test]
fn both_editors_need_the_same_symbols() {
    let editors = Editors::new();
    assert_fails(
        &editors.compare("sed -i 's/^symbols=.*/symbols=missing System/' \"$O/vscode.state\""),
        "PASS",
        "FAIL",
        "symbols in vscode: missing System",
    );
    assert_fails(
        &editors.compare("sed -i 's/^packages=.*/packages=4 def/' \"$O/zed.state\""),
        "PASS",
        "FAIL",
        "different symbol packages: '4 def' and '5 abc'",
    );
}

#[test]
fn the_container_reports_a_runner_that_failed_after_its_picture() {
    let editors = Editors::new();
    let container = editors
        .machine
        .path("checkout/crates/al-test-harness/editor-e2e/container");
    let montage = editors.machine.path("bin/montage");
    program(&montage, "echo both > \"${@: -1}\"");
    program(&container.join("run-vscode.sh"), "echo frame > \"$OUT\"");
    for (code, expected) in [(0, Some(0)), (4, Some(1))] {
        program(
            &container.join("run-zed.sh"),
            &format!("echo frame > \"$OUT\"; exit {code}"),
        );
        let frames = editors.machine.path("frames");
        let output = editors
            .machine
            .bash()
            .env("OUTD", &frames)
            .arg(container.join("compare.sh"))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), expected, "{}", text(&output));
        assert!(frames.join("compare.png").exists());
        assert!(text(&output).contains(&format!("CHILD_EXIT: zed {code}, vscode 0")));
    }
}
