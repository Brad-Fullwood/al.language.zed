//! Differential test: the native pure-Rust `.app` emitter (`al-explorer
//! pack-native`) vs Microsoft's reference compiler `alc`.
//!
//! Both compile the SAME self-contained AL project (no BC/base-app symbols, so
//! `alc` needs no package cache) and we assert the produced `.app`s are
//! structurally identical:
//!   - the zip entry set matches,
//!   - `SymbolReference.json` is semantically identical (the symbol table alc
//!     publishes — methods, fields, ids, the FNV method-id hashes, …),
//!   - `NavxManifest.xml` matches except the unavoidable `<Build>` provenance
//!     line (timestamp + compiler name differ by construction).
//!
//! Instead of relying on a checked-in golden file, this runs the real compiler
//! when it is available.
//!
//! Gated on `AL_TOOL_PATH` pointing at a dir containing `alc.dll` (e.g. an
//! installed `ms-dynamics-smb.al` extension's `bin/linux`), plus `dotnet` on
//! PATH. These external-contract tests are ignored by default and must be run
//! explicitly with `--ignored`; missing prerequisites are failures in that
//! profile. The `.app` format is a 40-byte NAVX header followed by a zip payload.

#[path = "support/package.rs"]
mod package;
use package::{entry_names, read_app_entry};
use std::path::{Path, PathBuf};
use std::process::Command;

use al_test_harness::al_explorer_binary;

/// One self-contained AL source file: (relative path under `src/`, contents).
/// Every object here compiles with no `.alpackages` — only primitive/System
/// types and references within the project.
const CORPUS: &[(&str, &str)] = &[
    (
        "Color.Enum.al",
        "enum 50100 Color { Extensible = true; value(0; Red){Caption='Red';} value(1; Green){Caption='Green';} }",
    ),
    (
        "MoreColor.EnumExt.al",
        "enumextension 50100 MoreColor extends Color { value(2; Blue){Caption='Blue';} }",
    ),
    (
        "IGreeter.Interface.al",
        "interface IGreeter { procedure Greet(Name: Text): Text; }",
    ),
    // Interface ids hash the qualified name, the extended interfaces' ids and
    // the method ids, so cover a quoted name with several methods, not only the plain
    // interface above. A namespaced interface also matched alc's id but its
    // namespace tree layout differs, so it stays out of this corpus. Extending
    // interfaces are not extracted yet.
    (
        "IQuoted.Interface.al",
        "interface \"I Quoted\" { procedure Ping(); procedure Pong(Count: Integer): Boolean; }",
    ),
    (
        "SpikeIFoo.Interface.al",
        "interface \"Spike IFoo\" { procedure Foo(x: Integer): Boolean; }",
    ),
    (
        "Greeter.Codeunit.al",
        "codeunit 50101 Greeter implements IGreeter\n{\n    procedure Greet(Name: Text): Text begin exit('Hi'); end;\n}",
    ),
    (
        "Widget.Table.al",
        "table 50100 Widget\n{\n    fields { field(1;\"No.\";Code[20]){} field(2;Name;Text[100]){Caption='SEPA CT',Locked=true;} field(3;Qty;Decimal){} field(4;Kind;Enum Color){} }\n    keys { key(PK;\"No.\"){Clustered=true;} }\n}",
    ),
    (
        "WidgetCard.Page.al",
        "page 50100 WidgetCard\n{\n    PageType = Card; SourceTable = Widget; ApplicationArea = All;\n    layout { area(content) { group(General) { field(No; Rec.\"No.\"){} field(Name; Rec.Name){} field(Qty; Rec.Qty){} } } }\n    actions { area(processing) { action(DoIt) { ApplicationArea = All; trigger OnAction() begin Rec.Qty += 1; end; } } }\n}",
    ),
    (
        "WidgetQuery.Query.al",
        "query 50100 WidgetQuery\n{\n    QueryType = Normal;\n    elements { dataitem(W; Widget) { column(No; \"No.\"){} column(Qty; Qty){} } }\n}",
    ),
    (
        "WidgetAll.Perm.al",
        "permissionset 50100 WidgetAll { Assignable = true; Caption = 'Widget All'; Permissions = tabledata Widget = RIMD, table Widget = X; }",
    ),
    (
        "WidgetPort.Xmlport.al",
        "xmlport 50100 WidgetPort\n{\n    schema { textelement(Root) { tableelement(W; Widget) { fieldelement(No; W.\"No.\"){} fieldelement(Name; W.Name){} } } }\n}",
    ),
    (
        "WidgetReport.Report.al",
        "report 50100 WidgetReport\n{\n    Caption = 'Widget Report';\n    DefaultRenderingLayout = WidgetLayout;\n    dataset { dataitem(W; Widget) { column(No; \"No.\"){} column(Name; Name){} } }\n    rendering { layout(WidgetLayout) { Type = RDLC; LayoutFile = 'layout/Widget.rdl'; Caption = 'Widget layout'; } }\n}",
    ),
    (
        "WidgetExt.TableExt.al",
        "tableextension 50101 WidgetExt extends Widget { fields { field(50100; Note; Text[50]) { Caption = 'Note'; } } }",
    ),
    (
        "WidgetCardExt.PageExt.al",
        "pageextension 50101 WidgetCardExt extends WidgetCard { layout { addlast(content) { field(Note; Rec.Note) { ApplicationArea = All; Caption = 'Note'; } } } }",
    ),
    (
        "WidgetColorExt.EnumExt.al",
        "enumextension 50101 WidgetColorExt extends Color { value(3; Cyan) { Caption = 'Cyan'; } }",
    ),
    (
        "WidgetPermsExt.PermExt.al",
        "permissionsetextension 50101 WidgetPermsExt extends WidgetAll { Permissions = tabledata Widget = D; }",
    ),
    (
        "WidgetReportExt.ReportExt.al",
        "reportextension 50101 WidgetReportExt extends WidgetReport { dataset { add(W) { column(Quantity; Qty) { } } } }",
    ),
    (
        "WidgetRoleCenter.Page.al",
        "page 50101 WidgetRoleCenter { PageType = RoleCenter; Caption = 'Widget Role Center'; }",
    ),
    (
        "Widget.Profile.al",
        "profile WidgetProfile { Caption = 'Widget Profile'; RoleCenter = WidgetRoleCenter; }",
    ),
    (
        "Widget.ProfileExt.al",
        "profileextension WidgetProfileExt extends WidgetProfile { Caption = 'Widget Profile Extension'; }",
    ),
    (
        "Widget.ControlAddIn.al",
        "controladdin WidgetAddIn { RequestedHeight = 100; MinimumHeight = 50; VerticalStretch = true; }",
    ),
];

const APP_JSON: &str = r#"{
  "id": "22222222-3333-4444-5555-666666666666",
  "name": "DiffCorpus",
  "publisher": "AL",
  "version": "1.0.0.0",
  "runtime": "15.0",
  "target": "Cloud",
  "logo": "res/logo.png",
  "idRanges": [{ "from": 50100, "to": 50199 }],
  "dependencies": [],
  "resourceExposurePolicy": {
    "applyToDevExtension": true,
    "allowDebugging": true,
    "allowDownloadingSource": false,
    "includeSourceInSymbolFile": true
  }
}"#;

/// Locate `alc.dll` from `AL_TOOL_PATH`, returning the dll path if a live run is
/// possible (the dll exists and `dotnet` is on PATH).
fn alc_dll() -> Option<PathBuf> {
    let dir = std::env::var_os("AL_TOOL_PATH")?;
    let dll = PathBuf::from(dir).join("alc.dll");
    if !dll.is_file() {
        return None;
    }
    // `dotnet --version` must succeed (alc is run as `dotnet alc.dll`).
    Command::new("dotnet")
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(dll)
}

fn write_project(root: &Path) {
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(root.join(".alpackages")).unwrap();
    std::fs::write(root.join("app.json"), APP_JSON).unwrap();
    for (name, body) in CORPUS {
        std::fs::write(src.join(name), body).unwrap();
    }
    std::fs::create_dir_all(root.join("layout")).unwrap();
    std::fs::create_dir_all(root.join("res")).unwrap();
    std::fs::write(root.join("layout/Widget.rdl"), b"<Report />").unwrap();
    std::fs::write(root.join("res/logo.png"), b"PNG").unwrap();
}

/// Parse a (possibly BOM-prefixed) JSON document into a normalized value.
fn parse_json(bytes: &[u8]) -> serde_json::Value {
    let s = std::str::from_utf8(bytes)
        .unwrap()
        .trim_start_matches('\u{feff}');
    serde_json::from_str(s).expect("valid JSON")
}

/// `alc` does not promise a stable file-discovery order for sibling object
/// files. Object-group member order is not a symbol-reference semantic, while
/// member/property order inside each object is. Normalize only those top-level
/// groups, at the root and in each namespace, before comparing their object
/// payloads.
fn normalize_symbol_reference(mut value: serde_json::Value) -> serde_json::Value {
    let Some(root) = value.as_object_mut() else {
        return value;
    };
    for (name, group) in root.iter_mut() {
        let Some(items) = group.as_array_mut() else {
            continue;
        };
        if name == "Namespaces" {
            for namespace in items.iter_mut() {
                *namespace = normalize_symbol_reference(namespace.take());
            }
        }
        if !items.iter().all(serde_json::Value::is_object) {
            continue;
        }
        items.sort_by(|left, right| {
            let identity = |item: &serde_json::Value| {
                (
                    item.get("Id").and_then(serde_json::Value::as_i64),
                    item.get("Name")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                )
            };
            identity(left).cmp(&identity(right))
        });
    }
    value
}

fn copy_tree(source: &Path, destination: &Path) {
    std::fs::create_dir_all(destination).unwrap();
    for entry in std::fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        if source_path.is_dir() {
            copy_tree(&source_path, &destination_path);
        } else {
            std::fs::copy(&source_path, &destination_path).unwrap();
        }
    }
}

fn copy_package_cache(source: &Path, destination: &Path) -> usize {
    std::fs::create_dir_all(destination).unwrap();
    let mut copied = 0;
    for entry in std::fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let source_path = entry.path();
        if source_path.extension().and_then(|ext| ext.to_str()) != Some("app") {
            continue;
        }
        std::fs::copy(&source_path, destination.join(entry.file_name())).unwrap();
        copied += 1;
    }
    copied
}

/// Drop the single `<Build .../>` line (timestamp + compiler version differ by
/// construction between alc and the native emitter).
fn manifest_without_build(xml: &[u8]) -> String {
    std::str::from_utf8(xml)
        .unwrap()
        .lines()
        .filter(|l| !l.trim_start().starts_with("<Build "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The manifest with empty values for the build time and compiler version.
fn whole_manifest(app: &Path) -> String {
    let mut xml = String::from_utf8(read_app_entry(app, "NavxManifest.xml")).unwrap();
    for name in [" Timestamp=\"", " CompilerVersion=\""] {
        let start = xml.find(name).unwrap() + name.len();
        let end = start + xml[start..].find('"').unwrap();
        xml.replace_range(start..end, "");
    }
    xml
}

/// One project compiled by alc and by `pack-native`, each from its own copy,
/// because alc writes the generated translation file into the project.
struct BothBuilds {
    _root: tempfile::TempDir,
    alc: PathBuf,
    native: PathBuf,
}

/// The minimal manifest with `fields` added or replaced.
fn small_manifest(fields: serde_json::Value) -> serde_json::Value {
    let mut app = serde_json::json!({
        "id": "10000000-1111-2222-3333-123456789abc",
        "name": "Test App",
        "publisher": "Test Publisher",
        "version": "1.0.0.0",
        "runtime": "15.0",
        "target": "Cloud",
        "idRanges": [{ "from": 50100, "to": 50199 }],
        "dependencies": []
    });
    for (key, value) in fields.as_object().unwrap() {
        app[key] = value.clone();
    }
    app
}

fn write_files(root: &Path, app: &serde_json::Value, files: &[(&str, &str)]) {
    std::fs::create_dir_all(root.join(".alpackages")).unwrap();
    std::fs::write(root.join("app.json"), app.to_string()).unwrap();
    for (name, text) in files {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

fn run_alc(project: &Path, out: &Path, packages: &Path) -> String {
    let dll = alc_dll().expect("AL_TOOL_PATH/alc.dll and a working dotnet host are required");
    let output = Command::new("dotnet")
        .arg(&dll)
        .arg(format!("/project:{}", project.display()))
        .arg(format!("/out:{}", out.display()))
        .arg(format!("/packagecachepath:{}", packages.display()))
        .output()
        .expect("run alc");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn run_native(project: &Path, out: &Path) -> String {
    let output = Command::new(al_explorer_binary())
        .arg("pack-native")
        .arg("--project")
        .arg(project)
        .arg("--out")
        .arg(out)
        .output()
        .expect("run al-explorer pack-native");
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn build_both(fields: serde_json::Value, files: &[(&str, &str)]) -> BothBuilds {
    let app = small_manifest(fields);
    build_copies(|project| write_files(project, &app, files))
}

/// Build the project `write` puts into an empty folder, once per compiler.
fn build_copies(write: impl Fn(&Path)) -> BothBuilds {
    let root = tempfile::tempdir().unwrap();
    let (alc_project, native_project) = (root.path().join("alc"), root.path().join("native"));
    write(&alc_project);
    write(&native_project);
    let (alc, native) = (root.path().join("alc.app"), root.path().join("native.app"));
    let output = run_alc(&alc_project, &alc, &alc_project.join(".alpackages"));
    assert!(alc.is_file(), "alc wrote no package:\n{output}");
    let output = run_native(&native_project, &native);
    assert!(native.is_file(), "pack-native wrote no package:\n{output}");
    BothBuilds {
        _root: root,
        alc,
        native,
    }
}

impl BothBuilds {
    fn symbols(app: &Path) -> serde_json::Value {
        normalize_symbol_reference(parse_json(&read_app_entry(app, "SymbolReference.json")))
    }

    fn manifest(app: &Path) -> String {
        manifest_without_build(&read_app_entry(app, "NavxManifest.xml"))
    }

    /// Entry names, symbol file, manifest and the named entries are equal.
    fn assert_equal(&self, entries: &[&str]) {
        assert_eq!(entry_names(&self.alc), entry_names(&self.native));
        assert_eq!(Self::manifest(&self.alc), Self::manifest(&self.native));
        assert_eq!(Self::symbols(&self.alc), Self::symbols(&self.native));
        for entry in entries {
            assert_eq!(
                String::from_utf8_lossy(&read_app_entry(&self.alc, entry)),
                String::from_utf8_lossy(&read_app_entry(&self.native, entry)),
                "{entry}"
            );
        }
    }
}

#[test]
#[ignore = "requires AL_TOOL_PATH/alc.dll and dotnet; run with --ignored"]
fn native_emit_follows_the_project_preprocessor_symbols_like_alc() {
    let pick = r##"#if PICKONE
codeunit 50100 Ordinary
{
    procedure F(x: Integer)
    var
        PickedLbl: Label 'Picked';
    begin
        Message(PickedLbl);
    end;
#if Second and not NOPE
    procedure G() begin end;
#endif
}
table 50100 "Picked Table" { Caption = 'Picked table'; fields { field(1; No; Code[20]) { Caption = 'Picked no.'; } } }
#else
table 50101 "Other Table" { Caption = 'Other table'; fields { field(1; No; Code[20]) { Caption = 'Other no.'; } } }
codeunit 50101 Other
{
    procedure B()
    var
        OtherLbl: Label 'Other';
    begin
        Message(OtherLbl);
    end;
#if PICKONE
    procedure (( not AL
#endif
}
#endif
"##;
    for symbols in [
        serde_json::json!(["PICKONE", "Second"]),
        serde_json::json!(["PICKONE"]),
        serde_json::json!([]),
    ] {
        build_both(
            serde_json::json!({ "preprocessorSymbols": symbols }),
            &[("src/Pick.Codeunit.al", pick)],
        )
        .assert_equal(&["TextData/Test%20App.TextData.en-US.xliff"]);
    }
}

/// The cases al-emit runs without the compiler. Both compilers write the same
/// manifest for a case without a `code`, and alc refuses the others with the
/// code in the `alc` field.
#[test]
#[ignore = "requires AL_TOOL_PATH/alc.dll and dotnet; run with --ignored"]
fn alc_and_the_native_build_agree_on_each_manifest() {
    let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!(
        "../../al-emit/tests/fixtures/manifest_cases.json"
    ))
    .unwrap();
    let check = |case: &serde_json::Value| -> Option<String> {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let mut app = small_manifest(case["set"].clone());
        for field in case["unset"].as_array().into_iter().flatten() {
            app.as_object_mut().unwrap().remove(field.as_str().unwrap());
        }
        let source = "codeunit 50100 \"A\"\n{\n}\n";
        write_files(&project, &app, &[("src/A.al", source)]);
        let out = root.path().join("alc.app");
        let output = run_alc(&project, &out, &project.join(".alpackages"));
        let agrees = match case["alc"].as_str().unwrap_or("accepts") {
            "accepts" => out.is_file(),
            code => !out.is_file() && output.contains(&format!("error {code}:")),
        };
        if !agrees {
            return Some(format!("{}:\n{output}", case["name"]));
        }
        if case["alc"].is_string() || case["code"].is_string() {
            return None;
        }
        let native = root.path().join("native.app");
        let output = run_native(&project, &native);
        if !native.is_file() {
            return Some(format!("{}:\n{output}", case["name"]));
        }
        let (expected, written) = (whole_manifest(&out), whole_manifest(&native));
        (expected != written).then(|| format!("{}:\n{expected}\nnative:\n{written}", case["name"]))
    };
    let wrong: Vec<String> = std::thread::scope(|scope| {
        let workers: Vec<_> = cases
            .chunks(cases.len().div_ceil(3))
            .map(|part| scope.spawn(|| part.iter().filter_map(check).collect::<Vec<_>>()))
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    });
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The project whose package by alc al-emit's own tests compare against.
fn package_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../al-emit/tests/fixtures/package")
}

/// The project whose package by alc holds every kind of declared file.
fn resource_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../al-emit/tests/fixtures/resources")
}

/// The members of `DocComments.xml`, which alc lists by file in the order it
/// found the files.
fn documentation(app: &Path) -> Vec<String> {
    let text = String::from_utf8(read_app_entry(app, "DocComments.xml")).unwrap();
    let (_, members) = text.split_once("<members>").unwrap();
    let mut members: Vec<String> = members
        .split("</member>")
        .map(|member| member.trim().to_string())
        .collect();
    members.sort();
    members
}

#[test]
#[ignore = "requires AL_TOOL_PATH/alc.dll and dotnet; run with --ignored"]
fn native_documentation_translations_and_encoding_match_alc() {
    let built = build_copies(|project| {
        copy_tree(&package_fixture().join("project"), project);
        std::fs::create_dir_all(project.join(".alpackages")).unwrap();
    });
    let translations = [
        "Translations/Test%20App.g.xlf",
        "TextData/Test%20App.TextData.en-US.xliff",
        "TextData/Test%20App.TextData.fr-FR.xliff",
    ];
    built.assert_equal(&translations);
    assert_eq!(documentation(&built.alc), documentation(&built.native));

    // The stored package is what this compiler writes.
    let stored = package_fixture().join("alc.app");
    assert_eq!(entry_names(&stored), entry_names(&built.alc));
    assert_eq!(
        BothBuilds::manifest(&stored),
        BothBuilds::manifest(&built.alc)
    );
    assert_eq!(
        BothBuilds::symbols(&stored),
        BothBuilds::symbols(&built.alc)
    );
    assert_eq!(documentation(&stored), documentation(&built.alc));
    for entry in translations {
        assert_eq!(
            read_app_entry(&stored, entry),
            read_app_entry(&built.alc, entry)
        );
    }
}

/// The project that declares every resource, image and manifest field.
#[test]
#[ignore = "requires AL_TOOL_PATH/alc.dll and dotnet; run with --ignored"]
fn native_resources_and_manifest_fields_match_alc() {
    let fixture = resource_fixture();
    let built = build_copies(|project| {
        copy_tree(&fixture.join("project"), project);
        std::fs::create_dir_all(project.join(".alpackages")).unwrap();
    });
    let packed = |app: &Path| -> Vec<(String, Vec<u8>)> {
        entry_names(app)
            .into_iter()
            .filter(|name| {
                ["logo/", "media/", "resources/"]
                    .iter()
                    .any(|folder| name.starts_with(folder))
            })
            .map(|name| (name.clone(), read_app_entry(app, &name)))
            .collect()
    };
    let list = |app: &Path| {
        let mut list = parse_json(&read_app_entry(app, "PackagedResources.json"));
        let items = list["PackagedResources"].as_array_mut().unwrap();
        items.sort_by_key(|item| item["Name"].to_string());
        list
    };
    // The stored package is what this compiler writes.
    for app in [&built.native, &fixture.join("alc.app")] {
        assert_eq!(entry_names(&built.alc), entry_names(app));
        assert_eq!(whole_manifest(&built.alc), whole_manifest(app));
        assert_eq!(BothBuilds::symbols(&built.alc), BothBuilds::symbols(app));
        assert_eq!(packed(&built.alc), packed(app));
        assert_eq!(list(&built.alc), list(app));
    }
    assert!(packed(&built.alc).len() > 5);
}

/// The codes the native build gives for resources are the ones of alc.
#[test]
#[ignore = "requires AL_TOOL_PATH/alc.dll and dotnet; run with --ignored"]
fn alc_refuses_the_resources_the_native_build_refuses() {
    let long = format!("a/{}/{}.txt", "d".repeat(125), "f".repeat(121));
    let many: Vec<String> = (0..257).map(|n| format!("a/{n}.txt")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    let folder = serde_json::json!({ "resourceFolders": ["a"] });
    let cases = [
        ("AL0863", folder.clone(), vec![]),
        (
            "AL0862",
            serde_json::json!({ "resourceFolders": ["a", "b"] }),
            vec!["a/x.txt", "b/x.txt"],
        ),
        ("AL0859", folder.clone(), vec!["a/LICENSE"]),
        ("AL0859", folder.clone(), vec!["a/run.JS"]),
        ("AL0860", folder.clone(), vec![long.as_str()]),
        ("AL0861", folder, many),
        (
            "AL1001",
            serde_json::json!({ "screenshots": ["a/x.png"] }),
            vec![],
        ),
        ("AL1001", serde_json::json!({ "logo": "a/x.png" }), vec![]),
    ];
    for (code, fields, names) in cases {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let mut files = vec![("src/A.al", "codeunit 50100 \"A\"\n{\n}\n")];
        files.extend(names.into_iter().map(|name| (name, "1")));
        write_files(&project, &small_manifest(fields), &files);
        let (alc, native) = (root.path().join("alc.app"), root.path().join("native.app"));
        let output = run_alc(&project, &alc, &project.join(".alpackages"));
        assert!(!alc.is_file() && output.contains(code), "{code}:\n{output}");
        let output = run_native(&project, &native);
        assert!(
            !native.is_file() && output.contains(code),
            "{code}:\n{output}"
        );
    }
}

#[test]
#[ignore = "requires AL_TOOL_PATH, AL_PACKAGE_CACHE_PATH, and dotnet; run with --ignored"]
fn native_extensions_of_base_objects_match_alc() {
    let packages = std::env::var_os("AL_PACKAGE_CACHE_PATH")
        .map(PathBuf::from)
        .expect("AL_PACKAGE_CACHE_PATH is required for the Base Application differential");
    let app = small_manifest(serde_json::json!({
        "platform": "28.0.0.0",
        "application": "28.0.0.0",
        "features": ["TranslationFile"],
    }));
    let built = build_copies(|project| {
        write_files(
            project,
            &app,
            &[(
                "src/Extensions.al",
                r#"namespace Contoso.Extensions;

using Microsoft.Sales.Customer;
using Microsoft.Sales.Receivables;

/// <summary>Card.</summary>
pageextension 50100 "Card Ext" extends "Customer Card"
{
    layout
    {
        addlast(General)
        {
            field(Score; Rec.Score) { ApplicationArea = All; Enabled = false; }
            field(Balance2; Rec."Open Amount") { ApplicationArea = All; Visible = Shown; }
        }
        modify(Name) { Visible = false; Caption = 'Name 2'; }
    }
    actions
    {
        addlast(processing) { action(Rate) { Caption = 'Rate'; ApplicationArea = All; } }
        modify(NewSalesQuote) { Visible = false; }
    }
    var
        TempCustomer: Record Customer temporary;
        Shown: Boolean;
        RateLbl: Label 'Rate %1', Comment = '%1 = number';

    /// <summary>Rates.</summary>
    procedure RateIt(var Buffer: Record Customer temporary; Mode: Option Fast,"Very Slow")
    begin
    end;
}
tableextension 50100 "Customer Ext" extends Customer
{
    fields
    {
        field(50100; Score; Option) { OptionMembers = " ",Low,"Very High"; OptionCaption = ' ,Low,Very high'; }
        field(50101; "Open Amount"; Decimal)
        {
            FieldClass = FlowField;
            CalcFormula = sum("Cust. Ledger Entry"."Sales (LCY)" where("Customer No." = field("No."), Open = const(true)));
        }
    }
}
pagecustomization "List Custom" customizes "Customer List"
{
    actions { modify(NewSalesQuote) { Visible = false; } }
}
"#,
            )],
        );
        assert!(copy_package_cache(&packages, &project.join(".alpackages")) > 0);
    });
    built.assert_equal(&[
        "Translations/Test%20App.g.xlf",
        "TextData/Test%20App.TextData.en-US.xliff",
    ]);
    assert_eq!(documentation(&built.alc), documentation(&built.native));
}

#[test]
#[ignore = "requires AL_TOOL_PATH/alc.dll and dotnet; run with --ignored"]
fn alc_compiles_a_dependent_app_against_the_native_package() {
    let built = build_copies(|project| {
        copy_tree(&package_fixture().join("project"), project);
        std::fs::create_dir_all(project.join(".alpackages")).unwrap();
    });
    let app = small_manifest(serde_json::json!({
        "id": "20000000-1111-2222-3333-123456789abc",
        "name": "Dependent",
        "dependencies": [{
            "id": "10000000-aaaa-2222-3333-123456789abc",
            "name": "Test App",
            "publisher": "Test & Co",
            "version": "1.0.0.0"
        }],
        "idRanges": [{ "from": 50150, "to": 50199 }],
    }));
    let valid = r#"using Contoso.Documented;

codeunit 50150 Caller implements IDoc
{
    procedure Zed()
    var
        TempProbe: Record "Probe Table" temporary;
        Probe: Codeunit "Probe Mgt.";
        Kind: Enum "Doc Kind";
        Doc: Interface IDoc;
    begin
        TempProbe.Kind := TempProbe.Kind::"Second Two";
        Message(Probe.GetLabel(TempProbe, 1));
        Doc := Kind::"One & ""two""";
        Doc.Zed();
        Report.Run(Report::"Doc Rp");
    end;

    procedure Alp(): Integer
    begin
    end;
}
pageextension 50150 "More Ledgers" extends Ledgers
{
    layout { modify(Kind) { Visible = false; } }
    actions { addafter(Post) { action(Again) { } } }
}
"#;
    let hidden = r#"codeunit 50150 Caller
{
    procedure Wrong()
    var
        Probe: Codeunit "Probe Mgt.";
    begin
        Probe.Mine();
        Probe.Hidden();
        Probe.GetLabel('x');
    end;
}
"#;
    let root = tempfile::tempdir().unwrap();
    // The diagnostics and the symbol file when `dependency` is the package.
    let compile = |name: &str, dependency: &Path, source: &str| {
        let project = root.path().join(name);
        write_files(&project, &app, &[("src/Caller.al", source)]);
        std::fs::copy(dependency, project.join(".alpackages/Dependency.app")).unwrap();
        let out = project.join("out.app");
        let output = run_alc(&project, &out, &project.join(".alpackages"));
        let diagnostics: Vec<String> = output
            .lines()
            .filter_map(|line| line.split_once("src/Caller.al"))
            .map(|(_, diagnostic)| diagnostic.to_string())
            .collect();
        let symbols = out.is_file().then(|| BothBuilds::symbols(&out));
        (diagnostics, symbols)
    };
    let (diagnostics, symbols) = compile("valid", &built.native, valid);
    assert!(symbols.is_some(), "{diagnostics:#?}");
    assert_eq!(
        (diagnostics, symbols),
        compile("valid-alc", &built.alc, valid)
    );
    let (diagnostics, symbols) = compile("hidden", &built.native, hidden);
    assert!(symbols.is_none());
    assert_eq!(diagnostics.len(), 3, "{diagnostics:#?}");
    assert_eq!(
        (diagnostics, symbols),
        compile("hidden-alc", &built.alc, hidden)
    );
}

#[test]
#[ignore = "requires AL_TOOL_PATH/alc.dll and dotnet; run with --ignored"]
fn native_emit_matches_alc() {
    let dll = alc_dll().expect("AL_TOOL_PATH/alc.dll and a working dotnet host are required");
    let tmp = std::env::temp_dir().join(format!("al-diff-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    write_project(&tmp);

    // 1) Reference: alc.
    let alc_app = tmp.join("alc.app");
    let out = Command::new("dotnet")
        .arg(&dll)
        .arg(format!("/project:{}", tmp.display()))
        .arg(format!("/out:{}", alc_app.display()))
        .arg(format!(
            "/packagecachepath:{}",
            tmp.join(".alpackages").display()
        ))
        .output()
        .expect("run alc");
    assert!(
        alc_app.is_file(),
        "alc did not produce an .app:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // 2) Native emitter.
    let native_app = tmp.join("native.app");
    let out = Command::new(al_explorer_binary())
        .arg("pack-native")
        .arg("--project")
        .arg(&tmp)
        .arg("--out")
        .arg(&native_app)
        .output()
        .expect("run al-explorer pack-native");
    assert!(
        native_app.is_file(),
        "pack-native failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // 3a) Same entry set.
    assert_eq!(
        entry_names(&alc_app),
        entry_names(&native_app),
        "zip entry sets differ"
    );

    // 3b) SymbolReference.json semantically identical.
    let alc_sym = normalize_symbol_reference(parse_json(&read_app_entry(
        &alc_app,
        "SymbolReference.json",
    )));
    let native_sym = normalize_symbol_reference(parse_json(&read_app_entry(
        &native_app,
        "SymbolReference.json",
    )));
    assert_eq!(
        alc_sym, native_sym,
        "SymbolReference.json differs between alc and native emitter"
    );

    // 3c) NavxManifest.xml identical except the <Build> provenance line.
    let alc_manifest = manifest_without_build(&read_app_entry(&alc_app, "NavxManifest.xml"));
    let native_manifest = manifest_without_build(&read_app_entry(&native_app, "NavxManifest.xml"));
    assert_eq!(
        alc_manifest, native_manifest,
        "NavxManifest.xml differs (ignoring <Build>)"
    );

    // The supported generated assets are deterministic content, not merely
    // present archive entries. (The control-addin ZIP itself has ZIP metadata,
    // so its nested content is covered by the emitter unit tests.)
    for entry in [
        "layout/layout/Widget.rdl",
        "logo/logo.png",
        "ProfileSymbolReferences/WidgetProfile.json",
        "ProfileSymbolReferences/WidgetProfileExt.json",
        "addin/controladdins.dock",
        "navigation.xml",
    ] {
        assert_eq!(
            read_app_entry(&alc_app, entry),
            read_app_entry(&native_app, entry),
            "generated asset differs: {entry}"
        );
    }
    assert_eq!(
        read_app_entry(&alc_app, "TextData/DiffCorpus.TextData.en-US.xliff"),
        read_app_entry(&native_app, "TextData/DiffCorpus.TextData.en-US.xliff"),
        "XLIFF sources, trans-unit IDs/order, or metadata differ"
    );

    let _ = std::fs::remove_dir_all(&tmp);
    eprintln!(
        "OK: native .app matches alc {} for {} object kinds",
        dll.display(),
        CORPUS.len()
    );
}

#[test]
#[ignore = "requires AL_TOOL_PATH/alc.dll and dotnet; run with --ignored"]
fn native_emit_resolves_declared_alc_dependency_like_alc() {
    let dll = alc_dll().expect("AL_TOOL_PATH/alc.dll and a working dotnet host are required");
    let tmp = std::env::temp_dir().join(format!("al-dependency-diff-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let dependency = tmp.join("dependency");
    let dependent = tmp.join("dependent");
    std::fs::create_dir_all(dependency.join("src")).unwrap();
    std::fs::create_dir_all(dependency.join(".alpackages")).unwrap();
    std::fs::write(
        dependency.join("app.json"),
        r#"{"id":"11111111-2222-3333-4444-555555555555","name":"Dependency","publisher":"AL","version":"1.0.0.0","runtime":"15.0","target":"Cloud","idRanges":[{"from":50100,"to":50149}],"dependencies":[]}"#,
    )
    .unwrap();
    std::fs::write(
        dependency.join("src/Dependency.al"),
        "table 50100 \"Dependency Widget\" { fields { field(1; No; Code[20]) {} } keys { key(PK; No) { Clustered = true; } } }",
    )
    .unwrap();
    let dependency_app = dependency.join("Dependency.app");
    let output = Command::new("dotnet")
        .arg(&dll)
        .arg(format!("/project:{}", dependency.display()))
        .arg(format!("/out:{}", dependency_app.display()))
        .arg(format!(
            "/packagecachepath:{}",
            dependency.join(".alpackages").display()
        ))
        .output()
        .expect("run alc for dependency");
    assert!(
        dependency_app.is_file(),
        "dependency alc failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    std::fs::create_dir_all(dependent.join("src")).unwrap();
    std::fs::create_dir_all(dependent.join(".alpackages")).unwrap();
    std::fs::copy(
        &dependency_app,
        dependent.join(".alpackages/Dependency.app"),
    )
    .unwrap();
    std::fs::write(
        dependent.join("app.json"),
        r#"{"id":"99999999-2222-3333-4444-555555555555","name":"Dependent","publisher":"AL","version":"1.0.0.0","runtime":"15.0","target":"Cloud","idRanges":[{"from":50100,"to":50149}],"dependencies":[{"id":"11111111-2222-3333-4444-555555555555","name":"Dependency","publisher":"AL","version":"1.0.0.0"}]}"#,
    )
    .unwrap();
    std::fs::write(
        dependent.join("src/UsesDependency.al"),
        "codeunit 50100 UsesDependency { procedure Accept(var Value: Record \"Dependency Widget\") begin end; }",
    )
    .unwrap();
    let alc_app = dependent.join("alc.app");
    let output = Command::new("dotnet")
        .arg(&dll)
        .arg(format!("/project:{}", dependent.display()))
        .arg(format!("/out:{}", alc_app.display()))
        .arg(format!(
            "/packagecachepath:{}",
            dependent.join(".alpackages").display()
        ))
        .output()
        .expect("run alc for dependent");
    assert!(
        alc_app.is_file(),
        "dependent alc failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let native_app = dependent.join("native.app");
    let output = Command::new(al_explorer_binary())
        .args(["pack-native", "--project"])
        .arg(&dependent)
        .arg("--out")
        .arg(&native_app)
        .output()
        .expect("run native dependent build");
    assert!(
        native_app.is_file(),
        "native dependent build failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(entry_names(&alc_app), entry_names(&native_app));
    assert_eq!(
        normalize_symbol_reference(parse_json(&read_app_entry(
            &alc_app,
            "SymbolReference.json"
        ))),
        normalize_symbol_reference(parse_json(&read_app_entry(
            &native_app,
            "SymbolReference.json"
        ))),
        "dependency-qualified SymbolReference.json differs"
    );
    assert_eq!(
        manifest_without_build(&read_app_entry(&alc_app, "NavxManifest.xml")),
        manifest_without_build(&read_app_entry(&native_app, "NavxManifest.xml")),
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Field names that are keywords, names of the layout around the field, names
/// that become identical as a control name, and types a page can refuse.
const HOSTILE_SOURCES: &str = r#"table 50100 Thing
{
    fields
    {
        field(1; ID; Integer) { }
        field(2; "Begin"; Integer) { }
        field(3; "End"; Integer) { }
        field(4; "Key"; Integer) { }
        field(5; "True"; Boolean) { }
        field(6; "Group"; Code[20]) { }
        field(7; "General"; Code[20]) { }
        field(8; "Group2"; Code[20]) { }
        field(9; "Options"; Integer) { }
        field(10; "Content"; Integer) { }
        field(11; "Thing"; Integer) { }
        field(12; "Amount (LCY)"; Decimal) { }
        field(13; "Amount LCY"; Decimal) { }
        field(14; "2nd Reminder"; Boolean) { }
        field(15; "A ""B"" %"; Integer) { }
        field(16; "%"; Integer) { }
        field(17; "Größe"; Integer) { }
        field(18; Notes; Blob) { }
        field(19; Picture; Media) { }
        field(20; Pictures; MediaSet) { }
        field(21; "Record"; RecordId) { }
        field(22; "Table"; Guid) { }
        field(23; "Report"; DateFormula) { }
        field(24; "Processing"; Duration) { }
    }
    keys { key(PK; ID) { Clustered = true; } }
}
table 50101 "Begin"
{
    fields { field(1; "Begin"; Integer) { } }
    keys { key(PK; "Begin") { Clustered = true; } }
}
table 50102 "%"
{
    fields { field(1; "Data"; Integer) { } }
    keys { key(PK; "Data") { Clustered = true; } }
}
codeunit 50100 "Begin"
{
    procedure "Begin"() begin end;
    procedure "Post It"() begin end;
    procedure PostIt() begin end;
    procedure "Größe"() begin end;
    procedure "%"() begin end;
    procedure "It's"() begin end;
}
"#;

#[test]
#[ignore = "requires AL_TOOL_PATH, AL_PACKAGE_CACHE_PATH, and dotnet; run with --ignored"]
fn alc_compiles_every_generated_object() {
    let tables = [
        "Thing",
        "Begin",
        "%",
        "Customer",
        "Item",
        "Sales Header",
        "Company Information",
        "Incoming Document Attachment",
    ];
    assert_generated_objects_compile(serde_json::json!([]), HOSTILE_SOURCES, &tables);

    // Without the feature, `Rec` on a page of this table is the field.
    let source = r#"table 50103 "Rec"
{
    fields { field(1; "Rec"; Integer) { } field(2; "Begin"; Integer) { } }
    keys { key(PK; "Rec") { Clustered = true; } }
}
"#;
    assert_generated_objects_compile(
        serde_json::json!(["NoImplicitWith"]),
        &format!("{HOSTILE_SOURCES}{source}"),
        &["Thing", "Rec"],
    );
}

/// Generates a page of each type and a report for every table, and two test
/// codeunits, and compiles them in one project with `alc`.
fn assert_generated_objects_compile(features: serde_json::Value, sources: &str, tables: &[&str]) {
    let packages = std::env::var_os("AL_PACKAGE_CACHE_PATH")
        .map(PathBuf::from)
        .expect("AL_PACKAGE_CACHE_PATH is required for the Base Application tables");
    let project = tempfile::tempdir().unwrap();
    let app = small_manifest(serde_json::json!({
        "platform": "28.0.0.0",
        "application": "28.0.0.0",
        "features": features,
    }));
    write_files(project.path(), &app, &[("src/Things.al", sources)]);
    let cache = project.path().join(".alpackages");
    assert!(copy_package_cache(&packages, &cache) > 0);

    let mut requests = Vec::new();
    for table in tables {
        for page_type in ["List", "Card", "Document"] {
            requests.push(vec!["page", "--table", table, "--page-type", page_type]);
        }
        requests.push(vec!["report", "--table", table]);
    }
    requests.push(vec!["test", "--subject", "Begin"]);
    requests.push(vec!["test", "--subject", "Sales-Post"]);

    // Saved after the last request, so a generated object is not an input.
    let mut generated = Vec::new();
    for (id, request) in (50110..).zip(&requests) {
        let output = Command::new(al_explorer_binary())
            .current_dir(project.path())
            .args(["--json", "generate"])
            .args(request)
            .args(["--id", &id.to_string(), "--name", &format!("A \"B\" {id}")])
            .output()
            .expect("run al-explorer generate");
        let reply: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{request:?}: {error}: {output:?}"));
        let code = reply["code"]
            .as_str()
            .unwrap_or_else(|| panic!("{request:?}: {reply}"));
        generated.push((format!("src/Generated{id}.al"), code.to_string()));
    }
    al_test_harness::stop_project_daemon(project.path());
    for (name, code) in &generated {
        std::fs::write(project.path().join(name), code).unwrap();
    }

    let out = project.path().join("generated.app");
    let log = run_alc(project.path(), &out, &cache);
    let errors: Vec<_> = log
        .lines()
        .filter(|line| line.contains(": error "))
        .collect();
    assert!(errors.is_empty(), "{}", errors.join("\n"));
    assert!(out.is_file(), "{log}");
}

#[test]
#[ignore = "requires AL_TOOL_PATH, AL_PACKAGE_CACHE_PATH, and dotnet; run with --ignored"]
fn native_emit_matches_alc_for_base_app_bindings_and_resources() {
    let dll = alc_dll().expect("AL_TOOL_PATH/alc.dll and a working dotnet host are required");
    let package_cache = std::env::var_os("AL_PACKAGE_CACHE_PATH")
        .map(PathBuf::from)
        .expect("AL_PACKAGE_CACHE_PATH is required for the Base Application differential");
    assert!(
        package_cache.is_dir(),
        "AL_PACKAGE_CACHE_PATH is not a directory: {}",
        package_cache.display()
    );

    let tmp = std::env::temp_dir().join(format!("al-base-app-diff-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("data")
        .join("emit_base_app_project");
    copy_tree(&fixture, &tmp);
    let copied = copy_package_cache(&package_cache, &tmp.join(".alpackages"));
    assert!(
        copied > 0,
        "AL_PACKAGE_CACHE_PATH contains no top-level .app packages"
    );

    let alc_app = tmp.join("alc.app");
    let output = Command::new("dotnet")
        .arg(&dll)
        .arg(format!("/project:{}", tmp.display()))
        .arg(format!("/out:{}", alc_app.display()))
        .arg(format!(
            "/packagecachepath:{}",
            tmp.join(".alpackages").display()
        ))
        .output()
        .expect("run alc for Base Application fixture");
    assert!(
        alc_app.is_file(),
        "Base Application fixture alc failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let native_app = tmp.join("native.app");
    let output = Command::new(al_explorer_binary())
        .args(["pack-native", "--project"])
        .arg(&tmp)
        .arg("--out")
        .arg(&native_app)
        .output()
        .expect("run native Base Application fixture build");
    assert!(
        native_app.is_file(),
        "native Base Application fixture build failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        entry_names(&alc_app),
        entry_names(&native_app),
        "Base Application fixture archive entry sets differ"
    );
    assert_eq!(
        normalize_symbol_reference(parse_json(&read_app_entry(
            &alc_app,
            "SymbolReference.json"
        ))),
        normalize_symbol_reference(parse_json(&read_app_entry(
            &native_app,
            "SymbolReference.json"
        ))),
        "Base Application fixture SymbolReference.json differs"
    );
    assert_eq!(
        manifest_without_build(&read_app_entry(&alc_app, "NavxManifest.xml")),
        manifest_without_build(&read_app_entry(&native_app, "NavxManifest.xml")),
        "Base Application fixture NavxManifest.xml differs (ignoring <Build>)"
    );
    for entry in ["layout/layout/EmitterCustomer.rdl", "logo/logo.png"] {
        assert_eq!(
            read_app_entry(&alc_app, entry),
            read_app_entry(&native_app, entry),
            "Base Application fixture resource differs: {entry}"
        );
    }
    let xliff_entry = "TextData/Emitter%20Base%20App%20Differential.TextData.en-US.xliff";
    assert_eq!(
        read_app_entry(&alc_app, xliff_entry),
        read_app_entry(&native_app, xliff_entry),
        "Base Application XLIFF sources, trans-unit IDs/order, or metadata differ"
    );

    let _ = std::fs::remove_dir_all(&tmp);
    eprintln!(
        "OK: Base Application control/property/page-customization bindings and resources match alc {}",
        dll.display()
    );
}

/// emitter-02: an extension in a dependency that is named like the base object
/// it extends ("Customer Card") must not become the owner of that name. alc
/// writes the Base Application id into `TargetObject`. The native emitter took
/// the first package that held any object of that name, here the dependency.
#[test]
#[ignore = "requires AL_TOOL_PATH, AL_PACKAGE_CACHE_PATH, and dotnet; run with --ignored"]
fn native_extension_target_names_the_declaring_app_like_alc() {
    let dll = alc_dll().expect("AL_TOOL_PATH/alc.dll and a working dotnet host are required");
    let package_cache = std::env::var_os("AL_PACKAGE_CACHE_PATH")
        .map(PathBuf::from)
        .expect("AL_PACKAGE_CACHE_PATH is required for the extension target differential");
    let tmp = std::env::temp_dir().join(format!("al-ext-target-diff-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let dependency = tmp.join("dependency");
    let dependent = tmp.join("dependent");
    for project in [&dependency, &dependent] {
        std::fs::create_dir_all(project.join("src")).unwrap();
        assert!(copy_package_cache(&package_cache, &project.join(".alpackages")) > 0);
    }
    // "Dependency.app" sorts before the Microsoft_* packages, so a first-wins
    // name lookup meets the dependency's page extension before the Base page.
    std::fs::write(
        dependency.join("app.json"),
        r#"{"id":"11111111-2222-3333-4444-555555555555","name":"Dependency","publisher":"AL","version":"1.0.0.0","platform":"28.0.0.0","application":"28.0.0.0","runtime":"17.0","target":"Cloud","idRanges":[{"from":50100,"to":50149}]}"#,
    )
    .unwrap();
    std::fs::write(
        dependency.join("src/CustomerCard.PageExt.al"),
        "pageextension 50100 \"Customer Card\" extends \"Customer Card\" { }",
    )
    .unwrap();
    let dependency_app = dependency.join("Dependency.app");
    let output = Command::new("dotnet")
        .arg(&dll)
        .arg(format!("/project:{}", dependency.display()))
        .arg(format!("/out:{}", dependency_app.display()))
        .arg(format!(
            "/packagecachepath:{}",
            dependency.join(".alpackages").display()
        ))
        .output()
        .expect("run alc for dependency");
    assert!(
        dependency_app.is_file(),
        "dependency alc failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    std::fs::copy(
        &dependency_app,
        dependent.join(".alpackages/Dependency.app"),
    )
    .unwrap();
    std::fs::write(
        dependent.join("app.json"),
        r#"{"id":"99999999-2222-3333-4444-555555555555","name":"Dependent","publisher":"AL","version":"1.0.0.0","platform":"28.0.0.0","application":"28.0.0.0","runtime":"17.0","target":"Cloud","idRanges":[{"from":50100,"to":50149}],"dependencies":[{"id":"11111111-2222-3333-4444-555555555555","name":"Dependency","publisher":"AL","version":"1.0.0.0"}]}"#,
    )
    .unwrap();
    std::fs::write(
        dependent.join("src/DependentCard.PageExt.al"),
        "pageextension 50101 \"Dependent Card\" extends \"Customer Card\" { }",
    )
    .unwrap();
    let alc_app = dependent.join("alc.app");
    let output = Command::new("dotnet")
        .arg(&dll)
        .arg(format!("/project:{}", dependent.display()))
        .arg(format!("/out:{}", alc_app.display()))
        .arg(format!(
            "/packagecachepath:{}",
            dependent.join(".alpackages").display()
        ))
        .output()
        .expect("run alc for dependent");
    assert!(
        alc_app.is_file(),
        "dependent alc failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let native_app = dependent.join("native.app");
    let output = Command::new(al_explorer_binary())
        .args(["pack-native", "--project"])
        .arg(&dependent)
        .arg("--out")
        .arg(&native_app)
        .output()
        .expect("run native dependent build");
    assert!(
        native_app.is_file(),
        "native dependent build failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let target = |app: &Path| -> String {
        let doc = parse_json(&read_app_entry(app, "SymbolReference.json"));
        doc["PageExtensions"][0]["TargetObject"]
            .as_str()
            .expect("TargetObject")
            .to_string()
    };
    let alc_target = target(&alc_app);
    assert!(
        alc_target.starts_with("#437dbf0e84ff417a965ded2bb9650972#"),
        "alc should qualify with the Base Application id, got {alc_target}"
    );
    assert_eq!(alc_target, target(&native_app));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
#[ignore = "requires AL_TOOL_PATH and dotnet"]
fn report_extension_matches_alc_against_a_compiled_dependency() {
    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("base");
    let package = root.path().join("base.app");
    let manifest = small_manifest(serde_json::json!({"name": "Report Base"}));
    write_files(
        &base,
        &manifest,
        &[(
            "Base.al",
            include_str!("../../al-emit/tests/fixtures/report_dependency/Base.al"),
        )],
    );
    let output = run_alc(&base, &package, &base.join(".alpackages"));
    assert!(package.is_file(), "alc wrote no base package:\n{output}");

    let extension = small_manifest(serde_json::json!({
        "id": "20000000-1111-2222-3333-123456789abc",
        "name": "Report Extension",
        "dependencies": [{
            "id": manifest["id"], "name": manifest["name"],
            "publisher": manifest["publisher"], "version": manifest["version"]
        }]
    }));
    let built = build_copies(|project| {
        write_files(
            project,
            &extension,
            &[(
                "Extension.al",
                include_str!("../../al-emit/tests/fixtures/report_dependency/Extension.al"),
            )],
        );
        std::fs::copy(&package, project.join(".alpackages/base.app")).unwrap();
    });
    assert_eq!(
        BothBuilds::symbols(&built.native)["ReportExtensions"],
        BothBuilds::symbols(&built.alc)["ReportExtensions"]
    );
}
