//! Live semantic-bridge smoke test: when a real Microsoft AL toolchain is
//! available (the in-process .NET CodeAnalysis bridge), the `errorCodes` /
//! `builtinTypes` CLI surfaces must reflect it instead of reporting an empty
//! "requires ALTool" list.
//!
//! The dedicated `errorCodes` and `builtinTypes` RPCs lazily initialize the
//! semantic bridge, so they work before a diagnostics request populates caches.
//!
//! Gated on environment because the bridge needs:
//!   1. `AL_TOOL_PATH` pointing at a dir with `Microsoft.Dynamics.Nav.CodeAnalysis.dll`
//!      (e.g. an installed `ms-dynamics-smb.al` extension's `bin/linux`), and
//!   2. an `al-lsp` built with `--features semantic` on disk at `target/debug`.
//!
//! The self-contained suite reports this test as ignored. The Microsoft
//! contract profile runs it explicitly with `--ignored`; absent prerequisites
//! then fail instead of being counted as a passing test.
//!
//! Run it with:
//!   AL_TOOL_PATH=<ext>/bin/linux \
//!     cargo build -p al-lsp --bin al-lsp --features semantic && \
//!     AL_TOOL_PATH=<ext>/bin/linux cargo test -p al-test-harness --test semantic_bridge -- --ignored

use std::path::PathBuf;
use std::process::Command;

use al_test_harness::{al_explorer_binary, stop_project_daemon, test_project_dir};

/// The Microsoft contract profile regenerates all three files using one DLL.
/// Check their provenance even in CI jobs without a Microsoft installation.
#[test]
fn compiler_catalogs_share_the_same_toolchain() {
    let crates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let version = |path: &str| {
        let file = std::fs::File::open(crates.join(path)).unwrap();
        let catalog: serde_json::Value = serde_json::from_reader(file).unwrap();
        let version = catalog["toolchainVersion"].as_str().unwrap();
        assert!(!version.is_empty() && version != "unknown", "{path}");
        version.to_owned()
    };
    let pinned = version("al-syntax/data/record_methods.json");
    for path in [
        "al-syntax/data/property_catalog.json",
        "al-semantic/data/builtin_types.json",
    ] {
        assert_eq!(
            version(path),
            pinned,
            "regenerate {path} with the pinned AL toolchain"
        );
    }
}

/// Resolve the CodeAnalysis DLL the bridge would load, or `None` if the
/// environment isn't set up for a live run.
fn code_analysis_dll() -> Option<PathBuf> {
    let dir = std::env::var_os("AL_TOOL_PATH")?;
    let dll = PathBuf::from(dir).join("Microsoft.Dynamics.Nav.CodeAnalysis.dll");
    dll.is_file().then_some(dll)
}

fn al(args: &[&str]) -> (bool, String) {
    al_with(args, false)
}

/// Run al-explorer. With `live` set, a daemon it starts reads the error codes
/// from the compiler instead of the disk cache.
fn al_with(args: &[&str], live: bool) -> (bool, String) {
    let mut command = Command::new(al_explorer_binary());
    if live {
        command.env("AL_ERROR_CODES_LIVE", "1");
    } else {
        command.env_remove("AL_ERROR_CODES_LIVE");
    }
    let out = command
        .args(args)
        .current_dir(test_project_dir())
        .output()
        .expect("run al-explorer");
    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), combined)
}

#[test]
#[ignore = "requires AL_TOOL_PATH and a semantic-feature al-lsp; run with --ignored"]
fn error_codes_and_builtins_reflect_live_toolchain() {
    let dll = code_analysis_dll().expect(
        "AL_TOOL_PATH must point to a directory containing Microsoft.Dynamics.Nav.CodeAnalysis.dll",
    );
    eprintln!("live bridge against {}", dll.display());

    // The per-project daemon outlives the run that started it, so an ordinary
    // `cargo test --workspace` earlier in the same working tree leaves a
    // *non-semantic* `al-lsp` resident and this test would measure that binary
    // instead of the `--features semantic` one built for this profile. Retire it
    // first so the assertions below describe the current build.
    stop_project_daemon(&test_project_dir());

    let empty_hint = "got an empty catalog with a toolchain present. Is `al-lsp` built with \
         `--features semantic`?";

    check_error_codes();

    let (ok, out) = al(&["builtins"]);
    assert!(ok, "`al-explorer builtins` failed:\n{out}");
    assert!(
        !out.contains("No builtin types loaded"),
        "expected built-in types; {empty_hint}\n{out}"
    );
}

/// The `errorCodes` rows of a fresh daemon, whole and in pages of 250.
fn error_code_rows(live: bool) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    stop_project_daemon(&test_project_dir());
    let rows = |args: &[&str]| -> Vec<serde_json::Value> {
        let (ok, out) = al_with(args, live);
        assert!(ok, "`al-explorer {args:?}` failed:\n{out}");
        let json = out.lines().next().expect("one line of JSON");
        let page: serde_json::Value =
            serde_json::from_str(json).unwrap_or_else(|e| panic!("{e}: {out}"));
        // A paged answer wraps the rows in `items`.
        page.get("items")
            .unwrap_or(&page)
            .as_array()
            .cloned()
            .unwrap_or_else(|| panic!("no items: {out}"))
    };
    let whole = rows(&["--compact", "error-codes"]);
    let mut pages = Vec::new();
    for offset in (0..whole.len()).step_by(250) {
        let offset = offset.to_string();
        pages.extend(rows(&[
            "--compact",
            "--limit",
            "250",
            "--offset",
            &offset,
            "error-codes",
        ]));
    }
    (whole, pages)
}

fn row<'a>(rows: &'a [serde_json::Value], code: &str) -> &'a serde_json::Value {
    rows.iter()
        .find(|row| row["code"] == code)
        .unwrap_or_else(|| panic!("{code} is missing"))
}

/// Every code has a description and its severity, the list is sorted by code,
/// and the pages of a daemon that read the compiler and of one that read the
/// disk cache are the same.
fn check_error_codes() {
    let (live, live_pages) = error_code_rows(true);
    assert!(live.len() > 100, "{}", live.len());
    let codes: Vec<&str> = live.iter().map(|r| r["code"].as_str().unwrap()).collect();
    let mut sorted = codes.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(codes, sorted, "sorted by code, each code once");
    assert!(codes
        .iter()
        .all(|code| !code.starts_with("AL-") && *code != "AL0000"));
    let blank: Vec<&str> = live
        .iter()
        .filter(|r| {
            r["description"]
                .as_str()
                .is_none_or(|d| d.trim().is_empty())
        })
        .map(|r| r["code"].as_str().unwrap())
        .collect();
    assert!(blank.is_empty(), "codes without a description: {blank:?}");
    assert_eq!(live_pages, live, "the pages together are the whole list");

    let check = |rows: &[serde_json::Value]| {
        let error = row(rows, "AL0122");
        assert!(
            error["description"]
                .as_str()
                .unwrap()
                .contains("Cannot implicitly convert"),
            "{error}"
        );
        assert_eq!(error["severity"], "error");
        let warning = row(rows, "AL0432");
        assert!(
            warning["description"]
                .as_str()
                .unwrap()
                .contains("is marked for removal"),
            "{warning}"
        );
        assert_eq!(warning["severity"], "warning");
    };
    check(&live);

    let (cached, cached_pages) = error_code_rows(false);
    check(&cached);
    assert_eq!(cached, live);
    assert_eq!(cached_pages, live_pages);
}
