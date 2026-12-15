//! `al-explorer pack-native --validate` runs the Microsoft
//! AL compiler (alc) as an additional semantic compatibility oracle after the
//! always-on native syntax/project/binding verifier, and refuses to emit a .app
//! when either gate reports errors.
//!
//! The tests that need alc are ignored by default. Run them with `--ignored`
//! and `AL_TOOL_PATH` set. Missing prerequisites are then failures.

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
    validate_command(dir, dir, out)
}

/// The command for the project at `dir`, named on the command line as `named`.
fn validate_command(dir: &Path, named: &Path, out: &Path) -> Command {
    let config = dir.join("empty-config");
    std::fs::create_dir_all(&config).unwrap();
    let mut command = Command::new(al_explorer_binary());
    command
        .env("XDG_CONFIG_HOME", &config)
        .env("HOME", &config)
        .args(["pack-native", "--analyzers", "", "--project"])
        .arg(named)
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
    // The native verifier does not know the types of the operands, so this
    // case reaches alc.
    make_project(
        &dir,
        "codeunit 50100 C\n{\n    procedure Bad(): Integer begin exit(Today() * true); end;\n}",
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

/// A project in a folder with a space, and a nested source file with one. The
/// native verifier does not know the types of the operands, alc refuses them.
fn nested_project(root: &Path) -> std::path::PathBuf {
    let project = root.join("My App");
    make_project(&project, "codeunit 50100 C\n{\n}");
    std::fs::create_dir_all(project.join("src/sub folder")).unwrap();
    std::fs::write(
        project.join("src/sub folder/Bad.al"),
        "codeunit 50101 Bad\n{\n    procedure Run2(): Integer begin exit(Today() * true); end;\n}",
    )
    .unwrap();
    project
}

/// The diagnostics of a `--validate` run that alc refuses.
fn refused_diagnostics(command: &mut Command) -> Vec<serde_json::Value> {
    let output = command.arg("--json").output().unwrap();
    assert!(!output.status.success());
    let response: serde_json::Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!("{error}: {}", String::from_utf8_lossy(&output.stderr));
        });
    assert_eq!(response["microsoftSourceCompiled"], false, "{response:#}");
    response["diagnostics"].as_array().unwrap().clone()
}

/// `--validate` compiles a copy of the project that is gone afterwards. A
/// script in the place of `dotnet` prints what alc prints for the copy.
#[cfg(unix)]
#[test]
fn validation_diagnostics_name_the_files_of_the_project() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let project = nested_project(&root);
    let tools = root.join("tools");
    std::fs::create_dir(&tools).unwrap();
    for name in ["alc.dll", "Microsoft.Dynamics.Nav.CodeAnalysis.dll"] {
        std::fs::write(tools.join(name), "").unwrap();
    }
    let dotnet = tools.join("dotnet");
    std::fs::write(
        &dotnet,
        r#"#!/bin/sh
for argument in "$@"; do
    case "$argument" in /project:*) copy="${argument#/project:}" ;; esac
done
cat <<END
$copy/src/sub folder/Bad.al(3,46): error AL0118: The name 'Missing' does not exist in the current context.
$copy/app.json(1,2): warning AL0667: A field is being deprecated.
src/C.Codeunit.al(1,1): warning AL0432: A relative path.
$copy-2/Other.al(1,1): warning AL0001: A folder beside the copy.
/packages/Base.al(1,1): warning AL0002: A file outside the copy.
error AL1022: A package could not be found in the package cache folders: $copy/.alpackages, /packages
END
exit 1
"#,
    )
    .unwrap();
    std::fs::set_permissions(&dotnet, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = root.join("out.app");
    let command = |named: &Path| {
        let mut command = validate_command(&project, named, &out);
        command
            .current_dir(&root)
            .env("AL_TOOL_PATH", &tools)
            .env("AL_DOTNET_PATH", &dotnet);
        command
    };

    let bad = project.join("src/sub folder/Bad.al");
    let manifest = project.join("app.json");
    let codeunit = project.join("src/C.Codeunit.al");
    // The folder as an absolute path and relative to the working directory.
    for named in [project.as_path(), Path::new("My App")] {
        let diagnostics = refused_diagnostics(&mut command(named));
        let file = |code: &str| {
            let found = diagnostics.iter().find(|d| d["code"] == code);
            found.unwrap_or_else(|| panic!("{code}: {diagnostics:#?}"))["file"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(Path::new(&file("AL0118")), bad);
        assert_eq!(Path::new(&file("AL0667")), manifest);
        assert_eq!(Path::new(&file("AL0432")), codeunit);
        assert_eq!(Path::new(&file("AL1022")), manifest);
        for path in [bad.as_path(), &manifest, &codeunit] {
            assert!(path.is_file());
        }
        assert!(file("AL0001").ends_with("-2/Other.al"));
        assert!(!file("AL0001").starts_with(project.to_str().unwrap()));
        assert_eq!(file("AL0002"), "/packages/Base.al");
        let message = diagnostics.iter().find(|d| d["code"] == "AL1022").unwrap()["message"]
            .as_str()
            .unwrap();
        assert!(
            message.ends_with(&format!(
                "folders: {}, /packages",
                project.join(".alpackages").display()
            )),
            "{message}"
        );
    }

    let output = command(&project).output().unwrap();
    assert!(!output.status.success() && !out.exists());
    let text = String::from_utf8_lossy(&output.stderr);
    let expected = format!("{}:3:46: error AL0118: ", bad.display());
    assert!(text.contains(&expected), "{text}");
}

#[test]
#[ignore = "requires AL_TOOL_PATH/alc.dll and dotnet; run with --ignored"]
fn alc_diagnostics_name_the_files_of_the_project() {
    assert!(
        alc_available(),
        "AL_TOOL_PATH/alc.dll and a working dotnet host are required"
    );
    let root = tempfile::tempdir().unwrap();
    let project = nested_project(root.path());
    let out = root.path().join("out.app");
    let diagnostics = refused_diagnostics(&mut pack_validate_command(&project, &out));
    let error = diagnostics
        .iter()
        .find(|diagnostic| diagnostic["severity"] == "error")
        .unwrap_or_else(|| panic!("{diagnostics:#?}"));
    let expected = project.join("src/sub folder/Bad.al");
    assert_eq!(Path::new(error["file"].as_str().unwrap()), expected);
    assert!(!out.exists());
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
