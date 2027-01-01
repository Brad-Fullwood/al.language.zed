//! Exercise the installed task through the real CLI, with no tools on PATH.
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const ID: &str = "12345678-1234-4321-9abc-123456789abc";

fn project(dir: &Path) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("app.json"),
        json!({
            "id": ID, "version": "1.2.3.4", "name": "Sample", "publisher": "Example",
            "target": "Cloud", "runtime": "17.0", "platform": "28.0.0.0"
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        dir.join("src/Sample.al"),
        "codeunit 50100 Sample {
            // ORIGINAL_FILE_MARKER
            procedure Add(A: Integer; B: Integer): Integer
            begin
                exit(A + B);
            end;
        }",
    )
    .unwrap();
}

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_al-explorer"))
        .args(args)
        .current_dir(dir)
        .env("PATH", "")
        .env("AL_TOOL_PATH", dir.join("missing"))
        .output()
        .unwrap()
}

fn failure(dir: &Path, args: &[&str], code: &str) -> String {
    let output = run(dir, args);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["success"], false);
    assert_eq!(result["backend"], "native-compiled");
    assert_eq!(result["code"], code, "{result}");
    assert!(result["error"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(result.get("appPath").is_none());
    assert!(!result.to_string().contains(dir.to_str().unwrap()));
    result["error"].as_str().unwrap().to_owned()
}

#[test]
fn installed_task_uses_the_active_app_and_preserves_existing_files() {
    let tasks: Vec<Value> =
        serde_json::from_str(include_str!("../../../languages/al/tasks.json")).unwrap();
    let index = tasks
        .iter()
        .position(|t| t["label"] == "AL: Package (.app)")
        .unwrap();
    assert_eq!(tasks[index]["args"], json!(["package"]));
    let task = &tasks[index + 1];
    assert_eq!(task["label"], "AL: Build Compiled App (Generated AL)");
    assert_eq!(task["cwd"], "$ZED_DIRNAME");
    assert_eq!(task["command"], "al-explorer");
    assert_eq!(task["args"], json!(["pack-compiled"]));

    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("app with spaces");
    project(&root);
    project(&scratch.path().join("sibling"));
    let path = root.join(format!("output/{ID}_1.2.3.4.compiled.app"));
    let args = [task["args"][0].as_str().unwrap()];
    let built = run(&root.join("src"), &args);
    assert!(built.status.success(), "{built:?}");
    let report = String::from_utf8_lossy(&built.stdout);
    assert!(report.contains("inspectable generated AL"));
    assert!(report.contains("1 bytecode, 0 typed"));
    let previous = fs::read(&path).unwrap();
    let output = run(&root.join("src"), &args);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("already exists"),
        "{output:?}"
    );
    assert_eq!(fs::read(path).unwrap(), previous);
    failure(
        scratch.path(),
        &["pack-compiled", "--json"],
        "invalidProject",
    );
}

#[test]
fn bytecode_task_cannot_mistake_a_previous_mixed_build_for_its_output() {
    let tasks: Vec<Value> =
        serde_json::from_str(include_str!("../../../languages/al/tasks.json")).unwrap();
    let strict = tasks
        .iter()
        .find(|t| t["tags"] == json!(["al-pack-bytecode"]))
        .expect("Zed should offer the bytecode-only mode");
    assert_eq!(strict["label"], "AL: Build Compiled App (Require Bytecode)");
    assert_eq!(strict["cwd"], "$ZED_DIRNAME");
    assert_eq!(strict["command"], "al-explorer");
    assert_eq!(
        strict["args"],
        json!(["pack-compiled", "--require-bytecode"])
    );
    let args: Vec<_> = strict["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();

    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("app with spaces");
    project(&root);
    let src = root.join("src");
    let file = src.join("Sample.al");
    let integer = fs::read_to_string(&file).unwrap();
    fs::write(&file, integer.replace("Integer", "Text")).unwrap();
    let mixed = run(&src, &["pack-compiled"]);
    assert!(mixed.status.success(), "{mixed:?}");
    let previous = root.join(format!("output/{ID}_1.2.3.4.compiled.app"));
    let saved = fs::read(&previous).unwrap();
    let output = root.join(format!("output/{ID}_1.2.3.4.bytecode.app"));
    let refused = run(&src, &args);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(String::from_utf8_lossy(&refused.stderr).contains("inspectable AL expressions"));
    assert!(!output.exists());

    fs::write(file, integer).unwrap();
    let built = run(&src, &args);
    assert!(built.status.success(), "{built:?}");
    assert!(String::from_utf8_lossy(&built.stdout).contains("1 bytecode, 0 typed"));
    let artifact = fs::read(&output).unwrap();
    assert_eq!(run(&src, &args).status.code(), Some(1));
    assert_eq!(fs::read(output).unwrap(), artifact);
    assert_eq!(fs::read(previous).unwrap(), saved);
}

#[test]
fn strict_pricing_app_uses_instructions_for_both_numeric_types() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    project(root);
    let pricing = root.join("src/Price.al");
    let code = "codeunit 50101 Pricing {
        procedure Net(Price: Decimal; Discount: Decimal): Decimal
        begin
            exit(Price * (1 - Discount / 100));
        end;
    }";
    let args = ["pack-compiled", "--require-bytecode", "--json"];
    fs::write(&pricing, code.replace("Price: Decimal", "Price: Integer")).unwrap();
    let reason = failure(root, &args, "compiledEmissionFailed");
    assert!(reason.contains("inspectable AL expressions"));
    assert!(!root.join("output").exists());

    fs::write(pricing, code).unwrap();
    let output = run(root, &args);
    assert!(output.status.success(), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["bytecodeProcedures"], 2);
    assert_eq!(result["typedProcedures"], 0);
    let package = root.join(result["appPath"].as_str().unwrap());
    assert!(package.is_file() && package.ends_with(format!("{ID}_1.2.3.4.bytecode.app")));
}

#[test]
fn json_describes_a_standard_package_with_generated_source_and_public_symbols() {
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path();
    project(dir);
    let manifest = dir.join("app.json");
    let mut input: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    input["source"] = json!({"repositoryUrl": "https://example.invalid/ORIGINAL_REPO"});
    input["build"] = json!({"by": "ORIGINAL_BUILDER"});
    input["preprocessorSymbols"] = json!(["ORIGINAL_SYMBOL"]);
    input["resourceExposurePolicy"] = json!({
        "allowDebugging": true,
        "allowDownloadingSource": true,
        "includeSourceInSymbolFile": true,
        "applyToDevExtension": false,
    });
    fs::write(&manifest, input.to_string()).unwrap();
    let output = run(
        dir,
        &[
            "pack-compiled",
            "--require-bytecode",
            "--compact",
            "--out",
            "my build.app",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["success"], true);
    assert_eq!(result["format"], "standard-app");
    assert_eq!(result["backend"], "native-compiled");
    assert_eq!(result["bytecodeProcedures"], 1);
    assert_eq!(result["typedProcedures"], 0);
    assert!(
        result["sourceDisclosure"]
            .as_str()
            .unwrap()
            .contains("inspectable generated AL")
    );
    assert_eq!(result["appId"], ID);
    assert_eq!(result["version"], "1.2.3.4");
    assert_eq!(result["appPath"], "my build.app");
    let bytes = fs::read(dir.join("my build.app")).unwrap();
    assert_eq!(result["bytes"], bytes.len());
    let app = al_symbols::app_reader::read_app_bytes(&bytes).unwrap();
    assert_eq!(app.app_id, ID);
    assert_eq!(app.version, "1.2.3.4");
    assert!(app.objects.iter().any(|object| object.name == "Sample"
        && object.methods.iter().any(|method| method.name == "Add")));
    let contents = al_symbols::app_inspect::list_app_entries(&bytes).unwrap();
    assert!(contents.has_source());
    let mut generated = false;
    for entry in contents.entries {
        let data = al_symbols::app_inspect::read_app_entry(&bytes, &entry.name).unwrap();
        let text = String::from_utf8_lossy(&data);
        assert!(!text.contains("ORIGINAL_"), "{}", entry.name);
        if entry.name == "NavxManifest.xml" {
            for flag in [
                r#"AllowDebugging="false""#,
                r#"AllowDownloadingSource="false""#,
                r#"IncludeSourceInSymbolFile="false""#,
                r#"ApplyToDevExtension="true""#,
            ] {
                assert!(text.contains(flag), "{flag} missing from manifest");
            }
        }
        if entry.name.ends_with(".al") {
            // The integer-only fixture should compile to instructions. A
            // control flow loop alone could still contain the original sum.
            let compact: String = text.split_whitespace().collect();
            assert!(!compact.contains("exit(A+B)"));
            generated |=
                text.contains("while ") && text.contains("case ") && compact.contains("array[");
        }
    }
    assert!(generated, "expected a generated integer instruction loop");
    assert_eq!(fs::read_to_string(manifest).unwrap(), input.to_string());
    assert!(!dir.join("output").exists());
}

#[test]
fn strict_mode_refuses_typed_routines_page_triggers_and_apps_without_procedures() {
    let typed = "codeunit 50101 Greeting { procedure Hello(): Text begin exit('Hello'); end; }";
    let page =
        "page 50102 Preview { PageType = Card; trigger OnOpenPage() begin Message('Hi'); end; }";
    for (source, bytecode, typed_count) in [
        (typed, 0, 1),
        (typed, 1, 1),
        (page, 1, 1),
        ("page 50102 Preview { PageType = Card; }", 0, 0),
    ] {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        project(dir);
        let name = if bytecode == 0 {
            "Sample.al"
        } else {
            "Extra.al"
        };
        fs::write(dir.join("src").join(name), source).unwrap();
        let error = failure(
            dir,
            &["pack-compiled", "--require-bytecode", "--json"],
            "compiledEmissionFailed",
        );
        let reason = if typed_count == 0 {
            "at least one compiled procedure"
        } else {
            "inspectable AL expressions"
        };
        assert!(error.contains(reason), "{error}");
        assert!(!dir.join("output").exists());

        // The very same inputs must still build in the default Zed mode.
        let output = run(dir, &["pack-compiled", "--json"]);
        assert!(output.status.success(), "{output:?}");
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["bytecodeProcedures"], bytecode, "{result}");
        assert_eq!(result["typedProcedures"], typed_count, "{result}");
        if typed_count > 0 {
            assert!(
                result["sourceDisclosure"]
                    .as_str()
                    .unwrap()
                    .contains("AL expressions")
            );
        }
    }
}

#[test]
fn invalid_or_unsupported_source_does_not_fall_back_to_a_source_package() {
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path();
    project(dir);
    for source in [
        "codeunit 50101 Broken { procedure Invalid(",
        "table 50101 SampleTable { fields { field(1; Number; Integer) { } } }",
    ] {
        fs::write(dir.join("src/Additional.al"), source).unwrap();
        failure(dir, &["pack-compiled", "--json"], "compiledEmissionFailed");
        assert!(!dir.join("output").exists());
    }
}

#[test]
fn unsupported_inputs_do_not_create_output_or_copy_private_files() {
    for (field, attachment) in [
        (json!({"runtime": "9.0"}), "private/logo.png"),
        (json!({"resourceFolders": ["private"]}), "private/logo.png"),
        (json!({"logo": "private/logo.png"}), "private/logo.png"),
        (json!({}), "Translations/Sample.es-ES.xlf"),
    ] {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        project(dir);
        let manifest = dir.join("app.json");
        let mut app: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        app.as_object_mut()
            .unwrap()
            .extend(field.as_object().unwrap().clone());
        fs::write(manifest, app.to_string()).unwrap();
        let attachment = dir.join(attachment);
        fs::create_dir(attachment.parent().unwrap()).unwrap();
        fs::write(attachment, b"private fixture").unwrap();
        failure(dir, &["pack-compiled", "--json"], "compiledEmissionFailed");
        assert!(!dir.join("output").exists());
    }
}

#[test]
fn implicit_output_uses_the_manifest_identity_and_ignores_project_tool_settings() {
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().join("A project");
    project(&dir);
    fs::create_dir(dir.join(".vscode")).unwrap();
    fs::write(
        dir.join(".vscode/settings.json"),
        r#"{"al.useOfficialCompiler":true,"al.packageCachePath":"../unexpected","al.codeAnalyzers":["absent.dll"]}"#,
    ).unwrap();
    let output = run(
        scratch.path(),
        &["pack-compiled", "-p", "A project", "--json"],
    );
    assert!(output.status.success(), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let relative = Path::new("output").join(format!("{ID}_1.2.3.4.compiled.app"));
    assert_eq!(result["appPath"], relative.to_str().unwrap());
    assert!(dir.join(relative).is_file());
    assert!(!scratch.path().join("unexpected").exists());
}

#[test]
fn explicit_project_and_output_reject_collisions_and_non_app_targets() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    project(&root.join("My App"));
    fs::write(root.join("old.app"), b"unchanged").unwrap();
    for (file, code) in [
        ("old.app", "outputExists"),
        ("report.txt", "invalidOutput"),
        ("missing/new.app", "invalidOutput"),
    ] {
        failure(
            root,
            &[
                "pack-compiled",
                "--compact",
                "--project",
                "My App",
                "--out",
                file,
            ],
            code,
        );
    }
    assert_eq!(fs::read(root.join("old.app")).unwrap(), b"unchanged");
    assert!(!root.join("report.txt").exists());
    assert!(!root.join("My App/output").exists());
}

#[test]
fn invalid_manifest_is_reported_without_echoing_project_values() {
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path();
    project(dir);
    let manifest = dir.join("app.json");
    let app: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    for (field, value) in [
        ("id", dir.to_str().unwrap()),
        ("version", "1.2.3"),
        ("version", "1.2.3.2147483648"),
    ] {
        let mut bad = app.clone();
        bad[field] = value.into();
        fs::write(&manifest, bad.to_string()).unwrap();
        failure(dir, &["pack-compiled", "--json"], "invalidManifest");
    }
    assert!(!dir.join("output").exists());
}

#[cfg(unix)]
#[test]
fn redirected_implicit_output_and_dangling_destination_are_refused() {
    let scratch = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let dir = scratch.path();
    project(dir);
    std::os::unix::fs::symlink(outside.path(), dir.join("output")).unwrap();
    std::os::unix::fs::symlink(outside.path().join("target"), dir.join("link.app")).unwrap();
    failure(dir, &["pack-compiled", "--json"], "invalidOutput");
    failure(
        dir,
        &["pack-compiled", "--json", "--out", "link.app"],
        "outputExists",
    );
    assert!(dir.join("link.app").is_symlink());
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[test]
fn no_validation_server_or_shell_options() {
    let scratch = tempfile::tempdir().unwrap();
    project(scratch.path());
    for flag in [
        "--validate",
        "--server-instance",
        "--export",
        "--powershell",
    ] {
        let output = run(scratch.path(), &["pack-compiled", "--json", flag]);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap()["error"]
                .as_str()
                .unwrap()
                .contains(flag)
        );
    }
    let offline = run(scratch.path(), &["pack-compiled", "--ask-tenant", "--json"]);
    assert_eq!(offline.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&offline.stdout).contains("offline"));
    assert!(!scratch.path().join("output").exists());
}

#[test]
fn strict_local_pricing_artifacts_are_repeatable_and_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = include_str!("../../al-emit/tests/fixtures/strict-pricing/Probe.al");
    let file = root.join("Probe.al");
    fs::write(
        root.join("app.json"),
        include_str!("../../al-emit/tests/fixtures/strict-pricing/app.json"),
    )
    .unwrap();
    let args = ["pack-compiled", "--require-bytecode", "--json"];
    for invalid in [
        source.replace("local procedure Net", "procedure Net"),
        source.replace("Tax(Amount: Decimal)", "Tax(var Amount: Decimal)"),
        source.replace("Tax(Net(PrivateSubtotal, Discount))", "Tax()"),
        source.replace("Amount *= 0.175", "Amount := Tax(Amount)"),
    ] {
        fs::write(&file, invalid).unwrap();
        let reason = failure(root, &args, "compiledEmissionFailed");
        assert!(!reason.contains("PrivateSubtotal"));
        assert!(!root.join("output").exists());
        assert_eq!(fs::read_dir(root).unwrap().count(), 2);
    }
    fs::write(&file, source).unwrap();
    let build = |name: &str| {
        let output = run(root, &[args[0], args[1], args[2], "--out", name]);
        assert!(output.status.success(), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["bytecodeProcedures"], 3);
        assert_eq!(report["typedProcedures"], 0);
        let bytes = fs::read(root.join(name)).unwrap();
        let app = al_symbols::app_reader::read_app_bytes(&bytes).unwrap();
        assert!(
            app.objects
                .iter()
                .any(|obj| obj.name == "Probe" && obj.methods.iter().any(|m| m.name == "Score"))
        );
        let mut generated = Vec::new();
        for entry in al_symbols::app_inspect::list_app_entries(&bytes)
            .unwrap()
            .entries
        {
            assert!(!entry.name.ends_with("Probe.al"));
            let data = al_symbols::app_inspect::read_app_entry(&bytes, &entry.name).unwrap();
            let text = String::from_utf8_lossy(&data);
            let compact = text
                .split_whitespace()
                .collect::<String>()
                .to_ascii_lowercase();
            for marker in [
                "syntheticarithmetic",
                "privatesubtotal",
                "quantity*unitprice",
                "discount/100",
                "amount*=0.175",
                "tax(net(",
            ] {
                assert!(!compact.contains(marker), "{marker} in {}", entry.name);
            }
            if entry.name.ends_with(".al") {
                assert_eq!(compact.matches("while").count(), 3);
                assert_eq!(compact.matches("net(").count(), 1);
                assert_eq!(compact.matches("tax(").count(), 1);
                generated.push((entry.name, data));
            }
        }
        assert_eq!(generated.len(), 1);
        generated
    };
    // NAVX package IDs and build timestamps vary by design.
    assert_eq!(build("first.app"), build("second.app"));
    assert_eq!(fs::read_to_string(file).unwrap(), source);
    let mixed = run(root, &["pack-compiled", "--json"]);
    assert!(mixed.status.success(), "{mixed:?}");
    let report: Value = serde_json::from_slice(&mixed.stdout).unwrap();
    assert_eq!(report["bytecodeProcedures"], 2);
    assert_eq!(report["typedProcedures"], 1);
}

#[test]
fn strict_order_quantity_packages_only_the_generated_predicate() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    project(root);
    let file = root.join("src/Sample.al");
    let source = "codeunit 50100 Sample {
        procedure Eligible(Quantity: Integer): Boolean
        begin
            // OrderQuantityCanary
            exit(Quantity in [2..5, 10]);
        end;
        procedure CanShip(Qty: Integer; Available: Integer): Boolean
        begin
            exit((Qty > 0) and (Qty <= Available));
        end;
        procedure Allowed(Status: Integer; Override: Integer): Boolean
        begin
            exit((Status in [1,3..5]) or (Status = Override));
        end;
        procedure InStock(Qty: Integer; Available: Integer): Boolean
        begin
            if (Qty <= 0) or (Qty > Available) or (Available = 0) then exit(false);
            exit(true);
        end;
        procedure CanOrder(Status: Integer; Qty: Integer): Boolean
        begin
            if (Status in [1,3..5]) and (Qty > 0) then exit(true) else exit(false);
        end;
    }";
    let args = ["pack-compiled", "--require-bytecode", "--json"];
    for invalid in ["5..2", "2..Quantity", "2..5, 5", "2..5, 2147483648"] {
        fs::write(&file, source.replace("2..5, 10", invalid)).unwrap();
        failure(root, &args, "compiledEmissionFailed");
        assert!(!root.join("output").exists());
    }
    for invalid in [
        "Qty > 0 and (Qty <= Available)",
        "(Qty > 0) and (Qty div Available = 1)",
        "(Qty > 0) or (Qty < )",
    ] {
        fs::write(
            &file,
            source.replace("(Qty > 0) and (Qty <= Available)", invalid),
        )
        .unwrap();
        failure(root, &args, "compiledEmissionFailed");
        assert!(!root.join("output").exists());
    }
    for invalid in [
        "Qty <= 0 or Qty > Available",
        "(Qty <= 0) or (Qty > Available) and (Qty = 1)",
        "(Qty <= 0) or (Available div Qty > 1)",
        "(Qty <= 0) or (Eligible(Qty) = true)",
        "(Qty <= 0) or (Available > 0.1)",
    ] {
        fs::write(
            &file,
            source.replace(
                "(Qty <= 0) or (Qty > Available) or (Available = 0)",
                invalid,
            ),
        )
        .unwrap();
        failure(root, &args, "compiledEmissionFailed");
        assert!(!root.join("output").exists());
    }
    fs::write(&file, source).unwrap();
    let built = run(root, &args);
    assert!(built.status.success(), "{built:?}");
    let result: Value = serde_json::from_slice(&built.stdout).unwrap();
    assert_eq!(result["bytecodeProcedures"], 5);
    assert_eq!(result["typedProcedures"], 0);
    let bytes = fs::read(root.join(result["appPath"].as_str().unwrap())).unwrap();
    let app = al_symbols::app_reader::read_app_bytes(&bytes).unwrap();
    assert_eq!(app.objects[0].methods.len(), 5);
    let method = &app.objects[0].methods[0];
    assert_eq!(method.name, "Eligible");
    assert_eq!(method.return_type.as_deref(), Some("Boolean"));
    assert_eq!(method.parameters[0].type_name, "Integer");
    let mut generated = 0;
    for entry in al_symbols::app_inspect::list_app_entries(&bytes)
        .unwrap()
        .entries
    {
        assert!(!entry.name.ends_with("Sample.al"));
        let data = al_symbols::app_inspect::read_app_entry(&bytes, &entry.name).unwrap();
        let compact = String::from_utf8_lossy(&data)
            .split_whitespace()
            .collect::<String>()
            .to_ascii_lowercase();
        for marker in [
            "orderquantitycanary",
            "quantityin[",
            "[2..5,10]",
            "qty>0",
            "qty<=0",
            "qty>available",
            "qty<=available",
            "statusin[",
            "status=override",
            "[1,3..5]",
        ] {
            assert!(!compact.contains(marker), "{marker} in {}", entry.name);
        }
        if entry.name.ends_with(".al") {
            assert!(compact.contains("array[") && compact.contains("while"));
            generated += 1;
        }
    }
    assert_eq!(generated, 1);
}

#[test]
fn strict_eligible_preserves_boolean_api_and_hides_parameter_comparisons() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    project(root);
    let file = root.join("src/Sample.al");
    let source = "codeunit 50100 Sample {
        procedure Eligible(Quantity: Decimal; Minimum: Decimal): Boolean
        begin
            // EligibilityCanary
            if -0.01 > Quantity then
                exit(Quantity >= 1.0);
            if Quantity < Minimum then
                exit(Quantity = Minimum);
            exit(Quantity >= Minimum);
        end;
    }";
    let args = ["pack-compiled", "--require-bytecode", "--json"];
    for invalid in [
        "Quantity >= 1.000000000000000000",
        "Quantity >= 2147483648",
        "Quantity + Minimum >= Minimum",
    ] {
        fs::write(&file, source.replace("Quantity >= Minimum", invalid)).unwrap();
        failure(root, &args, "compiledEmissionFailed");
        assert!(!root.join("output").exists());
    }

    fs::write(file, source).unwrap();
    let built = run(root, &args);
    assert!(built.status.success(), "{built:?}");
    let result: Value = serde_json::from_slice(&built.stdout).unwrap();
    assert_eq!(result["bytecodeProcedures"], 1);
    assert_eq!(result["typedProcedures"], 0);
    let bytes = fs::read(root.join(result["appPath"].as_str().unwrap())).unwrap();
    let app = al_symbols::app_reader::read_app_bytes(&bytes).unwrap();
    let method = &app.objects[0].methods[0];
    assert_eq!(method.name, "Eligible");
    assert_eq!(method.return_type.as_deref(), Some("Boolean"));
    assert_eq!(method.parameters.len(), 2);
    for (arg, name) in method.parameters.iter().zip(["Quantity", "Minimum"]) {
        assert_eq!(arg.name, name);
        assert_eq!(arg.type_name, "Decimal");
        assert!(!arg.is_var);
    }
    let mut generated = false;
    for entry in al_symbols::app_inspect::list_app_entries(&bytes)
        .unwrap()
        .entries
    {
        let data = al_symbols::app_inspect::read_app_entry(&bytes, &entry.name).unwrap();
        let compact = String::from_utf8_lossy(&data)
            .split_whitespace()
            .collect::<String>()
            .to_ascii_lowercase();
        for marker in [
            "eligibilitycanary",
            "-0.01>quantity",
            "quantity>=1.0",
            "quantity<minimum",
            "quantity=minimum",
            "quantity>=minimum",
        ] {
            assert!(!compact.contains(marker), "{marker} in {}", entry.name);
        }
        if entry.name.ends_with(".al") {
            assert!(compact.contains("exit(true)") && compact.contains("exit(false)"));
            assert!(compact.contains("array[") && compact.contains("while"));
            generated = true;
        }
    }
    assert!(generated);
    let mixed = run(root, &["pack-compiled", "--json"]);
    assert!(mixed.status.success(), "{mixed:?}");
    let report: Value = serde_json::from_slice(&mixed.stdout).unwrap();
    assert_eq!(report["typedProcedures"], 1);
    assert_eq!(report["bytecodeProcedures"], 0);
}

#[test]
fn strict_pricing_helpers_and_native_manifest_checks_share_a_project() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    let manifest = include_str!("../../al-emit/tests/fixtures/strict-pricing/app.json");
    fs::write(
        root.join("Probe.al"),
        r#"codeunit 50100 Probe {
            procedure Variance(Actual: Decimal; Target: Decimal): Decimal
            begin
                exit(Round(Abs(Delta(Actual, Target)), 0.01));
            end;
            local procedure Delta(Actual: Decimal; Target: Decimal): Decimal
            begin
                exit(Actual - Target);
            end;
            procedure Points(Tier: Integer; Units: Integer): Integer
            begin
                exit(Weight(Tier) * Units);
            end;
            local procedure Weight(Tier: Integer): Integer
            begin
                case Tier of
                    1: exit(2);
                    2, 3: exit(4);
                    else exit(1);
                end;
            end;
        }"#,
    )
    .unwrap();
    let native = [
        "pack-native",
        "--project",
        ".",
        "--out",
        "native.app",
        "--json",
    ];
    let path = root.join("app.json");
    for (prefix, code) in [
        (r#""name":"Duplicate","#, "AL0317"),
        ("/* comment */", "AL1156"),
        ("]", "ALN0100"),
    ] {
        fs::write(&path, manifest.replacen('{', &format!("{{{prefix}"), 1)).unwrap();
        let output = run(root, &native);
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["diagnostics"][0]["code"], code, "{report}");
        let warning = code == "AL1156";
        assert_eq!(output.status.success(), warning, "{report}");
        assert_eq!(root.join("native.app").exists(), warning);
        if warning {
            assert_eq!(report["diagnostics"][0]["severity"], "warning");
            fs::remove_file(root.join("native.app")).unwrap();
        }
        // pack-compiled retains its strict JSON input contract.
        let message = failure(
            root,
            &["pack-compiled", "--require-bytecode", "--json"],
            "invalidManifest",
        );
        assert!(message.contains(code), "{message}");
        assert!(!message.contains("Duplicate"));
        assert!(!root.join("output").exists());
    }
    fs::write(&path, manifest).unwrap();
    let output = run(root, &native);
    assert!(output.status.success(), "{output:?}");
    let output = run(root, &["pack-compiled", "--require-bytecode", "--json"]);
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["bytecodeProcedures"], 4);
    assert_eq!(report["typedProcedures"], 0);
}
