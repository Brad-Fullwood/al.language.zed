//! Editor fixtures, applied code actions and every built-in `al-explorer new` template must compile with Microsoft's alc
//! at 0 errors and 0 warnings (audit findings emitter-04 and generators-06).
//!
//! Ignored by default. It needs `AL_TOOL_PATH` (the dir holding `alc.dll`),
//! `AL_PACKAGE_CACHE_PATH` (a dir with the Microsoft_*.app symbols) and a
//! working `dotnet`. The code action also needs a freshly built al-lsp.
//! A missing input fails the test. `make microsoft-contracts`
//! runs it with `--ignored`.

use std::path::Path;
use std::process::Command;

use al_project::scaffold::{create_project, ScaffoldConfig};

#[path = "support/subscribers.rs"]
mod subscribers;

#[path = "support/arguments.rs"]
mod arguments;
#[path = "support/fixture.rs"]
mod fixture;
#[path = "support/package.rs"]
mod package;
#[path = "support/refactors.rs"]
mod refactors;

const TEMPLATES: &[&str] = &[
    "default",
    "pte",
    "appsource",
    "library",
    "test",
    "copilot",
    "agent",
    "api",
];

#[test]
#[ignore = "Microsoft toolchain profile"]
fn every_template_compiles_with_alc_without_diagnostics() {
    let (alc, cache) = compiler();
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let mut failures = Vec::new();
    for template in TEMPLATES {
        let dir = root.join(template);
        let app = root.join(format!("{template}.app"));
        // The library call is what `al-explorer new` runs.
        let config = ScaffoldConfig {
            name: format!("A {template}"),
            publisher: "Audit".to_string(),
            template: template.parse().expect("built-in template name"),
            ..Default::default()
        };
        create_project(&dir, &config).unwrap_or_else(|e| panic!("new {template}: {e}"));
        if let Err(message) = compile(&alc, &cache, &dir, &app) {
            failures.push(format!("{template}: {message}"));
        }
    }
    assert!(
        failures.is_empty(),
        "alc diagnostics:\n{}",
        failures.join("\n")
    );
}

/// Test the complete project opened by the LSP and CLI suites, including
/// cross-object constraints the parser cannot check without Base App.
#[test]
#[ignore = "Microsoft toolchain profile"]
fn complete_editor_fixture_compiles_without_diagnostics() {
    let (alc, cache) = compiler();
    let project = fixture::isolated_test_project();
    let output = tempfile::tempdir().unwrap();
    compile(
        &alc,
        &cache,
        project.path(),
        &output.path().join("Editor.app"),
    )
    .unwrap();
}

#[tokio::test]
#[ignore = "Microsoft toolchain profile"]
async fn subscriber_editor_and_cli_fixtures_compile_before_and_after_internal_event_rename() {
    use al_test_harness::LspClient;
    use subscribers::LISTENERS;

    let (alc, cache) = compiler();
    let project = subscribers::project();
    let dir = project.path();
    let output = tempfile::tempdir().unwrap();
    compile(&alc, &cache, dir, &output.path().join("Subscribers.app")).unwrap();

    // A handler in an unopened file must be renamed along with the event.
    let hub = "Dispatcher.Codeunit.al";
    let publisher = std::fs::read_to_string(dir.join(hub)).unwrap();
    let subscriber = std::fs::read_to_string(dir.join(LISTENERS)).unwrap();
    let mut client = LspClient::spawn_zed(dir, serde_json::json!({"enableCodeAnalysis":false}))
        .await
        .unwrap();
    let version = client.open_file_no_wait(hub, &publisher).await;
    let (line, col) = refactors::find_position(&publisher, "OnDeliveryPlanned").unwrap();
    let edit = client
        .rename(hub, line, col + 1, "OnDeliveryScheduled")
        .await
        .unwrap();
    let updated = refactors::apply_workspace_edit(
        &edit,
        &[
            (&client.file_uri(hub), Some(version), &publisher),
            (&client.file_uri(LISTENERS), None, &subscriber),
        ],
    );
    client.shutdown().await;
    for ((file, previous), text) in [(hub, publisher), (LISTENERS, subscriber)]
        .into_iter()
        .zip(updated)
    {
        assert_eq!(
            text,
            previous.replace("OnDeliveryPlanned", "OnDeliveryScheduled")
        );
        std::fs::write(dir.join(file), text).unwrap();
    }
    compile(&alc, &cache, dir, &output.path().join("Rescheduled.app")).unwrap();
}

#[tokio::test]
#[ignore = "Microsoft toolchain profile"]
async fn qualified_argument_compiles_before_and_after_acceptance() {
    let (alc, cache) = compiler();
    let project = arguments::printer_project();
    let output = tempfile::tempdir().unwrap();
    let root = project.path();
    compile(&alc, &cache, root, &output.path().join("Before.app")).unwrap();
    arguments::select_spare_printer(root).await;
    compile(&alc, &cache, root, &output.path().join("After.app")).unwrap();
}

#[tokio::test]
#[ignore = "Microsoft toolchain profile"]
async fn call_and_parameter_rename_compiles_before_and_after_reopening() {
    let (alc, cache) = compiler();
    let project = refactors::same_name_project();
    let output = tempfile::tempdir().unwrap();
    compile(
        &alc,
        &cache,
        project.path(),
        &output.path().join("Before.app"),
    )
    .unwrap();
    refactors::rename_method_then_parameter(project.path()).await;
    compile(
        &alc,
        &cache,
        project.path(),
        &output.path().join("After.app"),
    )
    .unwrap();
}

#[test]
#[ignore = "Microsoft toolchain profile"]
fn work_order_editor_fixtures_compile_together() {
    let (alc, cache) = compiler();
    let project = al_test_harness::test_project_dir();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("work-orders");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    for file in std::iter::once("app.json").chain(al_test_harness::WORK_ORDER_FILES) {
        std::fs::copy(project.join(file), dir.join(file)).unwrap();
    }
    compile(&alc, &cache, &dir, &root.path().join("WorkOrders.app")).unwrap();
}

/// Quoted AL names can be valid XML yet still trigger AL0647 in a
/// parameter tag. Exercise the actual actions and compile the edited file.
#[tokio::test]
#[ignore = "Microsoft toolchain profile"]
async fn procedure_documentation_compiles_for_quoted_parameter_names() {
    use al_test_harness::LspClient;
    let (alc, cache) = compiler();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("documentation");
    std::fs::create_dir(&dir).unwrap();
    std::fs::copy(
        al_test_harness::test_project_dir().join("app.json"),
        dir.join("app.json"),
    )
    .unwrap();
    let file = "Driver.Codeunit.al";
    let mut text = r#"namespace Test;
codeunit 50141 Driver
{
    procedure "Post & Ship"(var "A & B": Text; Count: Integer) Done: Boolean
    begin
        "A & B" := 'Posted';
        Done := Count > 0;
    end;

    procedure Sum("A): End": Integer; "Qty; units": Integer)
    begin
        Message('%1', "A): End" + "Qty; units");
    end;
}"#
    .replace('\n', "\r\n");
    let mut client = LspClient::spawn_zed(dir.clone(), serde_json::Value::Null)
        .await
        .unwrap();
    client.open_file_no_wait(file, &text).await;
    for (version, signature) in ["procedure \"Post", "procedure Sum"]
        .into_iter()
        .enumerate()
    {
        let line = text.lines().position(|s| s.contains(signature)).unwrap() as u32;
        let actions = client.code_actions(file, line, line).await;
        text = refactors::apply_action(
            &actions,
            "Add procedure documentation",
            &client.file_uri(file),
            version as i32,
            &text,
        );
        client.change_file_no_wait(file, &text).await;
    }
    client.shutdown().await;
    assert_eq!(text.matches("/// <summary>").count(), 2);
    assert_eq!(text.matches("/// <returns>").count(), 1);
    assert!(text.contains("Description for A &amp; B."));
    assert!(text.contains("Description for Qty; units."));
    assert!(text.contains(r#"<param name="Count">"#));
    assert!(!text.replace("\r\n", "").contains('\n'));
    std::fs::write(dir.join(file), text).unwrap();
    compile(&alc, &cache, &dir, &root.path().join("Documentation.app")).unwrap();
}

/// Compile both snapshots. A passing result requires clean original fixtures,
/// one versioned document change per command, a working base/extension pair
/// and the same layout files in the generated applications.
#[tokio::test]
#[ignore = "Microsoft toolchain profile"]
async fn metadata_refactors_compile_together_before_and_after_acceptance() {
    use al_test_harness::LspClient;
    use refactors::*;
    let (alc, cache) = compiler();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("metadata");
    std::fs::create_dir(&dir).unwrap();
    std::fs::copy(
        al_test_harness::test_project_dir().join("app.json"),
        dir.join("app.json"),
    )
    .unwrap();
    let files = [
        ("Cards.Page.al", cards(), "Editable", AREA),
        ("Print.Report.al", reports(), "ExcelLayout", RENDER),
        (
            "Inventory.Page.al",
            inventory(),
            "Promoted = true",
            CONVERT_PAIR,
        ),
        (
            "Stock.PageExt.al",
            STOCK.to_owned(),
            "Promoted = true",
            CONVERT_RECEIVE,
        ),
    ];
    let lookup = lookup_page();
    std::fs::write(dir.join(TIP_PAGE), &lookup).unwrap();
    std::fs::write(dir.join(TIP_TABLE), TIP_DATA).unwrap();
    for (file, source, ..) in &files {
        std::fs::write(dir.join(file), source).unwrap();
    }
    let before = root.path().join("Before.app");
    let after = root.path().join("After.app");
    compile(&alc, &cache, &dir, &before).unwrap();
    let mut client = LspClient::spawn_zed(dir.clone(), serde_json::Value::Null)
        .await
        .unwrap();
    for (file, source, at, title) in files {
        let version = client.open_file_no_wait(file, &source).await;
        let uri = client.file_uri(file);
        let actions = refactors(&mut client, &uri, &source, at).await;
        let changed = apply_action(&actions, title, &uri, version, &source);
        assert_ne!(changed, source, "no change for {file}");
        client.change_file_no_wait(file, &changed).await;
        std::fs::write(dir.join(file), changed).unwrap();
    }
    let page = client.file_uri(TIP_PAGE);
    let table = client.file_uri(TIP_TABLE);
    let pv = client.open_file_no_wait(TIP_PAGE, &lookup).await;
    let tv = client.open_file_no_wait(TIP_TABLE, TIP_DATA).await;
    let actions = refactors(&mut client, &page, &lookup, "ToolTip =").await;
    let moved = apply_documents(
        &actions,
        MOVE_TIP,
        &[(&page, Some(pv), &lookup), (&table, Some(tv), TIP_DATA)],
    );
    assert!(!moved[0].contains("ToolTip"));
    assert!(moved[0].contains("ShowMandatory = true; // keep"));
    assert!(moved[1].contains("Comment = 'Buyer name';"));
    for (file, source) in [TIP_PAGE, TIP_TABLE].into_iter().zip(moved) {
        client.change_file_no_wait(file, &source).await;
        std::fs::write(dir.join(file), source).unwrap();
    }
    client.shutdown().await;
    compile(&alc, &cache, &dir, &after).unwrap();

    // A wrong LayoutFile can still compile. The compiler creates a blank
    // template for a new path. Compare the actual embedded files as well.
    let layouts = |path: &Path| {
        package::entry_names(path)
            .into_iter()
            .filter(|name| name.starts_with("layout/"))
            .collect::<Vec<_>>()
    };
    let names = layouts(&before);
    assert_eq!(names.len(), 4, "missing fixture layouts: {names:?}");
    assert_eq!(layouts(&after), names);
    for name in names {
        let original = package::read_app_entry(&before, &name);
        assert!(!original.is_empty(), "empty layout: {name}");
        assert!(
            package::read_app_entry(&after, &name) == original,
            "layout changed: {name}"
        );
    }
}

fn compiler() -> (std::path::PathBuf, std::path::PathBuf) {
    let tool =
        std::env::var_os("AL_TOOL_PATH").expect("AL_TOOL_PATH must name the dir holding alc.dll");
    let cache = std::env::var_os("AL_PACKAGE_CACHE_PATH")
        .expect("AL_PACKAGE_CACHE_PATH must name a dir with the Microsoft_*.app symbols");
    let alc = Path::new(&tool).join("alc.dll");
    assert!(alc.is_file(), "alc.dll not found at {}", alc.display());
    let dotnet_ok = Command::new("dotnet")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    assert!(dotnet_ok, "dotnet --version failed");

    (alc, cache.into())
}

fn compile(alc: &Path, cache: &Path, dir: &Path, app: &Path) -> Result<(), String> {
    let out = Command::new("dotnet")
        .env("DOTNET_ROLL_FORWARD", "Major")
        .arg(alc)
        .arg(format!("/project:{}", dir.display()))
        .arg(format!("/packagecachepath:{}", cache.display()))
        .arg(format!("/out:{}", app.display()))
        .output()
        .expect("run alc");
    // Scan both streams. A diagnostic on stderr would otherwise pass.
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let diagnostics: Vec<&str> = text
        .lines()
        .filter(|l| l.contains(": error ") || l.contains(": warning "))
        .collect();
    if !out.status.success() || !diagnostics.is_empty() {
        return Err(text);
    }
    if !app.is_file() {
        return Err(format!("no .app at {}", app.display()));
    }
    Ok(())
}
