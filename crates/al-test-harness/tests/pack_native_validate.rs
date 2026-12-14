//! `al-explorer pack-native --validate` runs the Microsoft
//! AL compiler (alc) as an additional semantic compatibility oracle after the
//! always-on native syntax/project/binding verifier, and refuses to emit a .app
//! when either gate reports errors.
//!
//! This external-contract suite is ignored by default. Run it explicitly with
//! `--ignored` and `AL_TOOL_PATH` set; missing prerequisites are then failures,
//! not passing skips.

use std::path::Path;
use std::process::Command;

use al_test_harness::al_explorer_binary;

fn alc_available() -> bool {
    let Some(dir) = std::env::var_os("AL_TOOL_PATH") else {
        return false;
    };
    if !Path::new(&dir).join("alc.dll").is_file() {
        return false;
    }
    Command::new("dotnet")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

const APP_JSON: &str = r#"{ "id": "33333333-4444-5555-6666-777777777777", "name": "ValidateProj", "publisher": "AL", "version": "1.0.0.0", "runtime": "14.0", "target": "Cloud", "idRanges": [{ "from": 50100, "to": 50149 }], "dependencies": [] }"#;

fn make_project(root: &Path, codeunit: &str) {
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(root.join(".alpackages")).unwrap();
    std::fs::write(root.join("app.json"), APP_JSON).unwrap();
    std::fs::write(src.join("C.Codeunit.al"), codeunit).unwrap();
}

/// Run `al-explorer pack-native --project <dir> --out <out> --validate`.
///
/// Hermetic: the user's Zed settings (`<config>/zed/settings.json`) can set
/// `al.codeAnalyzers`, and `--validate` would then run those analyzers on the
/// bare test app (AppSourceCop raises AS0051 and others). `XDG_CONFIG_HOME` and
/// `HOME` point at an empty scratch directory and `--analyzers ""` states the
/// analyzer list outright, so the result depends on the test project only.
fn pack_validate(dir: &Path, out: &Path) -> std::process::Output {
    pack_validate_command(dir, out)
        .output()
        .expect("run al-explorer pack-native --validate")
}

fn pack_validate_command(dir: &Path, out: &Path) -> Command {
    let config = dir.join("empty-config");
    std::fs::create_dir_all(&config).unwrap();
    let mut command = Command::new(al_explorer_binary());
    command
        .env("XDG_CONFIG_HOME", &config)
        .env("HOME", &config)
        .args(["pack-native", "--analyzers", "", "--project"])
        .arg(dir)
        .arg("--out")
        .arg(out)
        .arg("--validate");
    command
}

#[test]
#[ignore = "requires AL_TOOL_PATH/alc.dll and dotnet; run with --ignored"]
fn validate_passes_valid_project_and_emits() {
    assert!(
        alc_available(),
        "AL_TOOL_PATH/alc.dll and a working dotnet host are required"
    );
    let dir = std::env::temp_dir().join(format!("al-b1-ok-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    make_project(
        &dir,
        "codeunit 50100 C\n{\n    procedure Add(A: Integer; B: Integer): Integer begin exit(A + B); end;\n}",
    );
    let out = dir.join("ok.app");
    let res = pack_validate(&dir, &out);
    assert!(
        res.status.success() && out.is_file(),
        "valid project should validate and emit:\n{}\n{}",
        String::from_utf8_lossy(&res.stdout),
        String::from_utf8_lossy(&res.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "requires AL_TOOL_PATH/alc.dll and dotnet; run with --ignored"]
fn validate_refuses_parseable_but_invalid_project() {
    assert!(
        alc_available(),
        "AL_TOOL_PATH/alc.dll and a working dotnet host are required"
    );
    let dir = std::env::temp_dir().join(format!("al-b1-bad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // Parses fine, but `Missing` is not a procedure anywhere, so alc reports
    // AL0118. The native binding pass leaves undeclared calls to alc (its
    // function catalog is incomplete), so this case reaches alc. Bare undeclared
    // names are refused natively, see tests/pack_native_binding.rs.
    make_project(
        &dir,
        "codeunit 50100 C\n{\n    procedure Bad(): Integer begin exit(Missing(1)); end;\n}",
    );
    let out = dir.join("bad.app");
    let res = pack_validate(&dir, &out);
    assert!(
        !res.status.success(),
        "invalid project must fail validation:\n{}\n{}",
        String::from_utf8_lossy(&res.stdout),
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(
        !out.is_file(),
        "no .app must be written when validation fails (got one at {})",
        out.display()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The JSON result says apart from each other that alc compiled the source and
/// that the two packages were compared.
#[test]
#[ignore = "requires AL_TOOL_PATH/alc.dll and dotnet; run with --ignored"]
fn validate_reports_the_package_comparison() {
    assert!(
        alc_available(),
        "AL_TOOL_PATH/alc.dll and a working dotnet host are required"
    );
    let dir = std::env::temp_dir().join(format!("al-compare-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    make_project(
        &dir,
        "codeunit 50100 C\n{\n    /// <summary>Adds.</summary>\n    procedure Add(var temporary: Integer; B: Integer): Integer begin exit(temporary + B); end;\n}",
    );
    let out = dir.join("ok.app");
    let res = pack_validate_command(&dir, &out)
        .arg("--json")
        .output()
        .expect("run al-explorer pack-native --validate --json");
    let response: serde_json::Value = serde_json::from_slice(&res.stdout).unwrap_or_else(|error| {
        panic!("{error}: {}", String::from_utf8_lossy(&res.stderr));
    });
    assert_eq!(response["microsoftSourceCompiled"], true, "{response:#}");
    assert_eq!(
        response["microsoftPackageComparison"],
        serde_json::json!({
            "compared": ["entries", "manifest", "symbols", "files"],
            "equal": true,
            "differences": [],
        })
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `al.packageCachePath` names the symbol package folder. The project has no
/// `.alpackages`, so validation has to read the configured `pkgs` folder.
#[test]
#[ignore = "Microsoft toolchain profile"]
fn validate_uses_configured_package_cache() {
    assert!(
        alc_available(),
        "AL_TOOL_PATH/alc.dll and a working dotnet host are required"
    );
    let cache = std::env::var_os("AL_PACKAGE_CACHE_PATH")
        .expect("AL_PACKAGE_CACHE_PATH is required for the package cache test");
    let dir = std::env::temp_dir().join(format!("al-pkgcache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(dir.join(".vscode")).unwrap();
    std::fs::write(dir.join("app.json"), APP_JSON).unwrap();
    std::fs::write(
        src.join("C.Codeunit.al"),
        "codeunit 50100 C\n{\n    procedure Add(A: Integer; B: Integer): Integer begin exit(A + B); end;\n}",
    )
    .unwrap();
    std::fs::write(
        dir.join(".vscode/settings.json"),
        r#"{"al.packageCachePath": "pkgs"}"#,
    )
    .unwrap();

    let pkgs = dir.join("pkgs");
    std::fs::create_dir_all(&pkgs).unwrap();
    let mut copied = 0;
    for entry in std::fs::read_dir(&cache).unwrap() {
        let entry = entry.unwrap();
        let source = entry.path();
        if source.extension().and_then(|ext| ext.to_str()) != Some("app") {
            continue;
        }
        std::fs::copy(&source, pkgs.join(entry.file_name())).unwrap();
        copied += 1;
    }
    assert!(
        copied > 0,
        "AL_PACKAGE_CACHE_PATH contains no top-level .app packages"
    );

    let out = dir.join("ok.app");
    let res = pack_validate(&dir, &out);
    assert!(
        res.status.success() && out.is_file(),
        "project with a configured package cache should validate and emit:\n{}\n{}",
        String::from_utf8_lossy(&res.stdout),
        String::from_utf8_lossy(&res.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
