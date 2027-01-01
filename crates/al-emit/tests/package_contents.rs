//! What the native package holds for a project on disk, without Microsoft's
//! compiler. The expected shapes were read from packages alc 18.0.43.1464
//! built; `emit_differential.rs` in al-test-harness compares against alc live.

use al_emit::{build_verified_app_from_project, VerifiedBuild};
use serde_json::{json, Value};
use std::io::Read;
use std::path::Path;

struct Project(tempfile::TempDir);

impl Project {
    /// A project whose `app.json` is the minimal valid manifest with `fields`
    /// added or replaced, and the given files.
    fn new(fields: Value, files: &[(&str, &str)]) -> Self {
        let project = Project(tempfile::tempdir().unwrap());
        project.manifest(fields);
        for (path, text) in files {
            project.write(path, text.as_bytes());
        }
        project
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn write(&self, path: &str, bytes: &[u8]) {
        let path = self.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn manifest(&self, fields: Value) {
        let mut app = json!({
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
        self.write("app.json", app.to_string().as_bytes());
    }

    fn without_fields(&self, fields: &Value) {
        let mut app: Value =
            serde_json::from_slice(&std::fs::read(self.path().join("app.json")).unwrap()).unwrap();
        for field in fields.as_array().into_iter().flatten() {
            app.as_object_mut().unwrap().remove(field.as_str().unwrap());
        }
        self.write("app.json", app.to_string().as_bytes());
    }

    fn verify(&self) -> VerifiedBuild {
        build_verified_app_from_project(self.path(), "18.0.43.1464", "2026-01-01T00:00:00Z")
            .unwrap()
    }

    fn build(&self) -> Package {
        let built = self.verify();
        let app = built
            .app
            .unwrap_or_else(|| panic!("no package: {:?}", built.diagnostics));
        Package(app.bytes)
    }
}

struct Package(Vec<u8>);

impl Package {
    fn zip(&self) -> zip::ZipArchive<std::io::Cursor<&[u8]>> {
        zip::ZipArchive::new(std::io::Cursor::new(&self.0[40..])).unwrap()
    }

    fn names(&self) -> Vec<String> {
        let mut zip = self.zip();
        (0..zip.len())
            .map(|at| zip.by_index(at).unwrap().name().unwrap().into_owned())
            .collect()
    }

    fn bytes(&self, entry: &str) -> Vec<u8> {
        let mut out = Vec::new();
        self.zip()
            .by_name(entry)
            .unwrap_or_else(|_| panic!("no entry {entry}"))
            .read_to_end(&mut out)
            .unwrap();
        out
    }

    fn text(&self, entry: &str) -> String {
        String::from_utf8(self.bytes(entry)).unwrap()
    }

    fn symbols(&self) -> Value {
        serde_json::from_str(
            self.text("SymbolReference.json")
                .trim_start_matches('\u{feff}'),
        )
        .unwrap()
    }
}

/// `(id, name, method names)` of each codeunit the package exports.
fn codeunits(package: &Package) -> Vec<(i64, String, Vec<String>)> {
    package.symbols()["Codeunits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|object| {
            let methods = object["Methods"].as_array().cloned().unwrap_or_default();
            (
                object["Id"].as_i64().unwrap(),
                object["Name"].as_str().unwrap().to_string(),
                methods
                    .iter()
                    .map(|method| method["Name"].as_str().unwrap().to_string())
                    .collect(),
            )
        })
        .collect()
}

const PICK: &str = "#if PICKONE
codeunit 50100 Ordinary
{
    procedure F()
    var
        PickedLbl: Label 'Picked';
    begin
        Message(PickedLbl);
    end;
}
#else
codeunit 50101 Other
{
    procedure B()
    var
        OtherLbl: Label 'Other';
    begin
        Message(OtherLbl);
    end;
}
#endif
";

#[test]
fn the_package_exports_the_objects_of_the_active_preprocessor_branch() {
    let project = Project::new(
        json!({ "preprocessorSymbols": ["PICKONE", "Second"] }),
        &[("src/Pick.Codeunit.al", PICK)],
    );
    let picked = project.build();
    assert_eq!(
        codeunits(&picked),
        [(50100, "Ordinary".to_string(), vec!["F".to_string()])]
    );
    assert!(picked.text("NavxManifest.xml").contains(
        "  <PreprocessorSymbols>\n    <PreprocessorSymbol Name=\"PICKONE\" />\n    <PreprocessorSymbol Name=\"Second\" />\n  </PreprocessorSymbols>\n"
    ));

    // The same process builds again after the symbol is removed.
    project.manifest(json!({ "preprocessorSymbols": [] }));
    assert_eq!(
        codeunits(&project.build()),
        [(50101, "Other".to_string(), vec!["B".to_string()])]
    );
}

#[test]
fn a_symbol_in_another_case_stops_the_build() {
    // alc compares symbols case-sensitively and the parser does not.
    let project = Project::new(
        json!({ "preprocessorSymbols": ["pickone"] }),
        &[("src/Pick.Codeunit.al", PICK)],
    );
    let built = project.verify();
    assert!(built.app.is_none());
    assert_eq!(built.diagnostics.len(), 1, "{:?}", built.diagnostics);
    let diagnostic = &built.diagnostics[0];
    assert_eq!(
        (diagnostic.code, diagnostic.file.as_str(), diagnostic.line),
        ("ALN0003", "src/Pick.Codeunit.al", 1)
    );
}

#[test]
fn every_preprocessor_condition_form_selects_the_branch_alc_selects() {
    // The right column is what alc 18.0.43.1464 exports with PICKONE and Second.
    for (condition, taken) in [
        ("PICKONE", true),
        ("NOPE", false),
        ("not Second", false),
        ("PICKONE and Second", true),
        ("NOPE or Second", true),
        ("not (PICKONE and Second)", false),
        ("PICKONE and not NOPE", true),
    ] {
        let source = format!(
            "#if {condition}\ncodeunit 50100 Yes {{ }}\n#else\ncodeunit 50101 No {{ }}\n#endif\n"
        );
        let project = Project::new(
            json!({ "preprocessorSymbols": ["PICKONE", "Second"] }),
            &[("src/C.al", &source)],
        );
        let id = codeunits(&project.build())[0].0;
        assert_eq!(id == 50100, taken, "{condition}");
    }
    let project = Project::new(
        json!({ "preprocessorSymbols": ["PICKONE"] }),
        &[(
            "src/D.al",
            "#define LOCAL\n#undef PICKONE\n#if NOPE\ncodeunit 50100 A { }\n#elif LOCAL\ncodeunit 50101 B { }\n#endif\n#if PICKONE\ncodeunit 50102 C { }\n#else\ncodeunit 50103 D { }\n#endif\n",
        )],
    );
    let ids: Vec<i64> = codeunits(&project.build()).iter().map(|c| c.0).collect();
    assert_eq!(ids, [50101, 50103]);
}

#[test]
fn invalid_code_is_reported_only_in_the_active_branch() {
    let source = "codeunit 50100 Branches
{
#if BROKEN
    procedure (( broken ; :=
#else
    procedure Fine()
    begin
    end;
#endif
}
";
    let project = Project::new(json!({}), &[("src/B.al", source)]);
    assert_eq!(codeunits(&project.build())[0].2, ["Fine"]);

    project.manifest(json!({ "preprocessorSymbols": ["BROKEN"] }));
    let built = project.verify();
    assert!(built.app.is_none(), "the active branch does not parse");
    assert!(built
        .diagnostics
        .iter()
        .any(|d| d.file == "src/B.al" && d.line == 4));
}

#[test]
fn source_methods_keep_visibility_before_emission() {
    let source =
        include_str!("fixtures/package/project/src/For Review/Probe #1 (100%).Codeunit.al");
    let objects = al_emit::extract_objects(source, "Probe.al");
    let methods = &objects[0].entry.methods;
    let method = |name: &str| methods.iter().find(|m| m.name == name).unwrap();
    assert!(method("Hidden").is_internal && !method("Hidden").is_local);
    assert!(method("Mine").is_local && !method("Mine").is_internal);
    assert!(!method("GetLabel").is_internal);
}

#[test]
fn compiler_package_preserves_internal_methods() {
    let package = al_symbols::read_app_bytes(include_bytes!("fixtures/package/alc.app")).unwrap();
    let mut internal: Vec<_> = package
        .objects
        .iter()
        .flat_map(|object| &object.methods)
        .filter(|method| method.is_internal && !method.is_local)
        .map(|method| method.name.as_str())
        .collect();
    internal.sort_unstable();
    assert_eq!(internal, ["Hidden", "P3"]);
}

/// `fixtures/package/project` covers documentation comments, translations,
/// temporary records, profiles, request pages and entry names that need
/// encoding. `fixtures/package/alc.app` is what alc 18.0.43.1464 writes for it.
fn fixture() -> (Package, Package) {
    stored_fixture("package")
}

/// `fixtures/resources/project` declares every field of `app.json` that the
/// package records as it is, with a logo, screenshots and resource folders.
fn resource_fixture() -> (Package, Package) {
    stored_fixture("resources")
}

/// The native package of a fixture project, and the one alc wrote for it.
fn stored_fixture(name: &str) -> (Package, Package) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    let built = build_verified_app_from_project(
        &root.join("project"),
        "18.0.43.1464",
        "2026-01-01T00:00:00Z",
    )
    .unwrap();
    let app = built
        .app
        .unwrap_or_else(|| panic!("no package: {:?}", built.diagnostics));
    (
        Package(app.bytes),
        Package(std::fs::read(root.join("alc.app")).unwrap()),
    )
}

#[test]
fn the_package_has_the_entries_manifest_and_symbols_of_alcs_package() {
    let (native, alc) = fixture();
    let differences = al_symbols::app_compare::compare_apps(&native.0, &alc.0).unwrap();
    assert!(differences.is_empty(), "{differences:#?}");
}

#[test]
fn a_temporary_parameter_stays_temporary_in_the_symbol_file() {
    let (native, _) = fixture();
    let symbols = native.symbols();
    let codeunit = symbols["Codeunits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|codeunit| codeunit["Name"] == "Probe Mgt.")
        .unwrap();
    let parameter = &codeunit["Methods"][0]["Parameters"][0];
    assert_eq!(parameter["IsVar"], true);
    assert_eq!(
        parameter["TypeDefinition"],
        json!({ "Name": "Record", "Temporary": true, "Subtype": { "Name": "Probe Table", "Id": 50100 } })
    );
}

#[test]
fn entry_names_are_encoded_as_alc_encodes_them() {
    let (native, _) = fixture();
    let names = native.names();
    for name in [
        "src/src/For%2520Review/Probe%2520%25231%2520(100%2525).Codeunit.al",
        "src/src/D%C3%B8c/All.al",
        "Translations/Test%20App.g.xlf",
        "TextData/Test%20App.TextData.en-US.xliff",
        "ProfileSymbolReferences/Other_Ext.json",
    ] {
        assert!(names.iter().any(|entry| entry == name), "{name}: {names:?}");
    }
}

#[test]
fn translation_files_equal_alcs_byte_for_byte() {
    let (native, alc) = fixture();
    for entry in [
        "Translations/Test%20App.g.xlf",
        "TextData/Test%20App.TextData.en-US.xliff",
        "TextData/Test%20App.TextData.fr-FR.xliff",
    ] {
        assert_eq!(native.text(entry), alc.text(entry), "{entry}");
    }
}

#[test]
fn the_translation_file_is_packed_only_when_the_app_asks_for_it() {
    let project = Project::new(json!({}), &[("src/Pick.al", PICK)]);
    let translation = "Translations/Test%20App.g.xlf".to_string();
    assert!(!project.build().names().contains(&translation));
    project.manifest(json!({ "features": ["TranslationFile"] }));
    assert!(project.build().names().contains(&translation));
}

// Source order in the packaged .g.xlf measured with alc 18.1.43.24897.
#[test]
fn generate_captions_follows_alc_without_changing_text_data() {
    let project = Project::new(
        json!({"features": ["TranslationFile"]}),
        &[("Probe.al", include_str!("fixtures/GenerateCaptions.al"))],
    );
    let generated = "Translations/Test%20App.g.xlf";
    let data = "TextData/Test%20App.TextData.en-US.xliff";
    let sources = |package: &Package| {
        package
            .text(generated)
            .split("<source>")
            .skip(1)
            .map(|unit| unit.split_once("</source>").unwrap().0.to_owned())
            .collect::<Vec<_>>()
    };
    let base = project.build();
    assert_eq!(
        sources(&base),
        [
            "Explicit",
            "First,Second",
            "Id",
            "Status",
            "Custom title",
            "Run now"
        ]
    );
    project.manifest(json!({"features": ["TranslationFile", "generatecaptions"]}));
    let built = project.verify();
    assert!(!built.diagnostics.iter().any(|d| d.code == "ALN0109"));
    let captions = Package(
        built
            .app
            .unwrap_or_else(|| panic!("{:?}", built.diagnostics))
            .bytes,
    );
    assert_eq!(
        sources(&captions),
        [
            "Probe Table",
            "Explicit",
            "First,Second",
            "Id",
            "Status",
            " ,Open,In Progress",
            "Custom title",
            "Probe Page",
            "Tasks",
            "ExecuteTask",
            "Run now",
            "Probe Report",
            "Probe Query",
            "Probe Xml",
        ]
    );
    assert_eq!(base.bytes(data), captions.bytes(data));
    project.manifest(
        json!({"features": ["TranslationFile", "GenerateCaptions", "GenerateLockedTranslations"]}),
    );
    let locked = project.build();
    let mut expected = sources(&captions);
    expected.insert(6, "Private title".into());
    expected.insert(12, "Secret".into());
    assert_eq!(sources(&locked), expected);
    assert_eq!(
        locked.text(generated).matches(r#"translate="no""#).count(),
        2
    );
    assert_eq!(base.bytes(data), locked.bytes(data));
}

#[test]
fn generate_captions_keeps_warning_for_unverified_object_kinds() {
    let project = Project::new(
        json!({"features": ["TranslationFile", "GenerateCaptions"]}),
        &[("Probe.al", "table 50100 BaseTable { fields { field(1; Id; Integer) {} } }
            tableextension 50101 Extra extends BaseTable { fields { field(50100; ExtraField; Integer) {} } }")],
    );
    let built = project.verify();
    assert!(built.app.is_some(), "{:?}", built.diagnostics);
    assert!(built
        .diagnostics
        .iter()
        .any(|d| d.code == "ALN0109" && d.message.contains("GenerateCaptions")));
}

#[test]
fn documentation_comments_equal_alcs() {
    let (native, alc) = fixture();
    // alc lists the members by file in the order it found the files.
    let members = |package: &Package| {
        let text = package.text("DocComments.xml");
        let (_, members) = text.split_once("<members>").unwrap();
        let (members, _) = members.split_once("</members>").unwrap();
        let mut members: Vec<String> = members
            .split_inclusive("</member>")
            .map(|member| member.trim().to_string())
            .collect();
        members.sort();
        members
    };
    assert_eq!(members(&native), members(&alc));
    // alc writes the publisher `Test & Co` without escaping it.
    assert!(native
        .text("DocComments.xml")
        .contains("<publisher>Test &amp; Co</publisher>"));
}

#[test]
fn an_app_without_objects_that_need_permissions_has_an_empty_entitlement() {
    let project = Project::new(json!({}), &[("src/E.al", "enum 50100 E { }")]);
    assert!(project
        .build()
        .text("entitlement/10000000-1111-2222-3333-123456789abc.xml")
        .contains("  <ObjectEntitlements />\n</Entitlement>"));
}

/// Each case of `manifest_cases.json` changes one thing in a valid manifest.
/// `emit_differential.rs` in al-test-harness runs the same cases through alc
/// and compares with the `alc` field.
#[test]
fn a_wrong_manifest_field_is_refused_with_its_path() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/manifest_cases.json")).unwrap();
    let mut wrong = Vec::new();
    for case in &cases {
        let project = Project::new(case["set"].clone(), &[("src/A.al", OK_CODEUNIT)]);
        project.without_fields(&case["unset"]);
        let built = project.verify();
        let errors: Vec<_> = built
            .diagnostics
            .iter()
            .filter(|d| d.severity == al_emit::VerificationSeverity::Error)
            .collect();
        let Some(code) = case["code"].as_str() else {
            if built.app.is_none() || !errors.is_empty() {
                wrong.push(format!("{}: refused with {errors:?}", case["name"]));
            }
            continue;
        };
        let named = errors.iter().any(|error| {
            error.code == code
                && error.file == "app.json"
                && error.message.contains(case["path"].as_str().unwrap())
                && error
                    .message
                    .contains(case["expected"].as_str().unwrap_or_default())
        });
        if built.app.is_some() || !named {
            wrong.push(format!("{}: {:?}", case["name"], built.diagnostics));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} cases:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

const OK_CODEUNIT: &str = "codeunit 50100 \"A\"\n{\n}\n";

#[test]
fn absent_manifest_fields_keep_alcs_defaults() {
    let project = Project::new(json!({}), &[("src/A.al", OK_CODEUNIT)]);
    project.without_fields(&json!(["runtime", "target", "idRanges", "dependencies"]));
    let manifest = project.build().text("NavxManifest.xml");
    for expected in [
        r#" Runtime="18.0" Target="Cloud" ShowMyCode="False" />"#,
        r#"<IdRange MinObjectId="1" MaxObjectId="2147483647" />"#,
        "<Dependencies />",
        "<Features />",
        "<ResourceExposurePolicy />",
    ] {
        assert!(manifest.contains(expected), "{expected} in {manifest}");
    }
}

#[test]
fn manifest_values_are_normalized_as_alc_normalizes_them() {
    let project = Project::new(
        json!({
            "id": "{10000000-1111-2222-3333-1234567890AB}",
            "target": "onprem",
            "description": 1.5,
            "brief": true,
            "resourceExposurePolicy": { "allowDebugging": "TRUE", "allowDownloadingSource": 0 },
            "internalsVisibleTo": [
                { "id": "2000000011112222333312345678ABCD", "name": "Friend", "publisher": "P" }
            ],
            "idRanges": [{ "from": "50100", "to": 50149.0 }]
        }),
        &[("src/A.al", OK_CODEUNIT)],
    );
    let manifest = project.build().text("NavxManifest.xml");
    for expected in [
        r#"<App Id="10000000-1111-2222-3333-1234567890ab""#,
        r#" Brief="True" Description="1.5" "#,
        r#" Target="OnPrem" "#,
        r#"<ResourceExposurePolicy AllowDebugging="true" AllowDownloadingSource="false" "#,
        r#"<Module Id="20000000-1111-2222-3333-12345678abcd" Name="Friend" Publisher="P" />"#,
        r#"<IdRange MinObjectId="50100" MaxObjectId="50149" />"#,
    ] {
        assert!(manifest.contains(expected), "{expected} in {manifest}");
    }
}

#[test]
fn declared_manifest_fields_and_resources_equal_alcs() {
    let (native, alc) = resource_fixture();
    let differences = al_symbols::app_compare::compare_apps(&native.0, &alc.0).unwrap();
    assert!(differences.is_empty(), "{differences:#?}");
    for entry in [
        "logo/logo.png",
        "media/First%20shot.png",
        "media/second.png",
        "resources/Greeting.txt",
        "resources/sub%20folder/D%C3%A5ta%20(1)%2050%25.json",
        "resources/D%C3%A5ta%20(1)%2050%25.json",
        "resources/Public.xml",
    ] {
        assert_eq!(native.bytes(entry), alc.bytes(entry), "{entry}");
    }
    let manifest = |package: &Package| {
        let text = package.text("NavxManifest.xml");
        let (before, rest) = text.split_once(" Timestamp=\"").unwrap();
        let (_, after) = rest.split_once('"').unwrap();
        format!("{before}{after}")
    };
    assert_eq!(manifest(&native), manifest(&alc));
    let listing = |package: &Package| {
        // Each build makes up the IDs of its images.
        let text = package.text("MediaIdListing.xml");
        let parts = text.split('"').map(|part| match part.len() {
            36 if part.split('-').count() == 5 => "guid",
            _ => part,
        });
        parts.collect::<Vec<_>>().join("\"")
    };
    assert_eq!(listing(&native), listing(&alc));
    assert_eq!(listing(&native).matches("\"guid\"").count(), 4);
}

#[test]
fn the_resource_list_names_every_file_of_the_declared_folders() {
    let files = [
        ("src/A.al", OK_CODEUNIT),
        ("b/z.txt", "z"),
        ("b/a.txt", "a"),
    ];
    let list = |fields: Value| {
        let project = Project::new(fields, &files);
        project.write("a/.keep.txt", b"k");
        std::fs::create_dir(project.path().join("empty")).unwrap();
        let package = project.build();
        package
            .names()
            .contains(&"PackagedResources.json".to_string())
            .then(|| package.text("PackagedResources.json"))
    };
    assert_eq!(list(json!({})), None);
    let empty = "{\n  \"PackagedResources\": [],\n  \"ResourceNameToHashLookup\": {}\n}";
    for folders in [json!([]), json!([""]), json!(["empty"])] {
        let text = list(json!({ "resourceFolders": folders })).unwrap();
        assert_eq!(text, empty);
    }
    let text = list(json!({
        "runtime": "18.0", "publicResourceFolders": ["a"], "resourceFolders": ["./b"]
    }));
    let listed: Value = serde_json::from_str(&text.unwrap()).unwrap();
    assert_eq!(
        listed,
        json!({
            "PackagedResources": [
                { "Name": "a.txt", "ContentHash": null, "IsPublic": false },
                { "Name": "z.txt", "ContentHash": null, "IsPublic": false },
                { "Name": ".keep.txt", "ContentHash": null, "IsPublic": true }
            ],
            "ResourceNameToHashLookup": { "a.txt": null, "z.txt": null, ".keep.txt": null }
        })
    );
}

#[test]
fn an_al_file_in_a_resource_folder_is_a_source_and_a_resource() {
    let project = Project::new(
        json!({ "resourceFolders": ["assets"] }),
        &[("assets/A.Codeunit.al", OK_CODEUNIT)],
    );
    let names = project.build().names();
    for name in ["src/assets/A.Codeunit.al", "resources/A.Codeunit.al"] {
        assert!(names.iter().any(|entry| entry == name), "{name}: {names:?}");
    }
}

/// The code alc reports, or `ALN0108` where alc packs something else than the
/// file or stops with an exception.
#[test]
fn a_resource_that_can_not_be_packed_stops_the_build() {
    let folders = |names: &[&str]| json!({ "resourceFolders": names });
    let long = format!("a/{}/{}.txt", "d".repeat(125), "f".repeat(121));
    let cases: Vec<(&str, Value, Vec<&str>, &str)> = vec![
        ("AL0863", folders(&["nope"]), vec![], "'nope'"),
        (
            "AL0863",
            folders(&["a/x.txt"]),
            vec!["a/x.txt"],
            "'a/x.txt'",
        ),
        (
            "AL0862",
            folders(&["a", "b"]),
            vec!["a/x.txt", "b/x.txt"],
            "x.txt",
        ),
        ("AL0859", folders(&["a"]), vec!["a/LICENSE"], "/a/LICENSE"),
        ("AL0859", folders(&["a"]), vec!["a/run.JS"], "/a/run.JS"),
        ("AL0860", folders(&["a"]), vec![&long], "250"),
        ("ALN0108", folders(&["a/"]), vec!["a/x.txt"], "a/"),
        ("ALN0108", folders(&["../a"]), vec![], "../a"),
        ("ALN0108", folders(&["/usr"]), vec![], "/usr"),
        ("ALN0108", folders(&["a"]), vec!["a/x#1.txt"], "a/x#1.txt"),
        (
            "AL1001",
            json!({ "screenshots": ["a/x.png"] }),
            vec![],
            "'a/x.png'",
        ),
        (
            "AL1001",
            json!({ "screenshots": ["a"] }),
            vec!["a/x.png"],
            "'a'",
        ),
        ("AL1001", json!({ "logo": "a/x.png" }), vec![], "'a/x.png'"),
        ("AL1001", json!({ "logo": " " }), vec![], "' '"),
        ("ALN0108", json!({ "logo": "../x.png" }), vec![], "../x.png"),
        (
            "ALN0108",
            json!({ "logo": "a/x#.png" }),
            vec!["a/x#.png"],
            "a/x#.png",
        ),
        (
            "ALN0108",
            json!({ "screenshots": ["a/x#.png"] }),
            vec!["a/x#.png"],
            "a/x#.png",
        ),
    ];
    // Two names that differ in case are one file on the default file systems of
    // macOS and Windows.
    #[cfg(target_os = "linux")]
    let cases = [
        cases,
        vec![(
            "ALN0108",
            folders(&["a"]),
            vec!["a/x.txt", "a/X.txt"],
            "X.txt",
        )],
    ]
    .concat();
    let mut wrong = Vec::new();
    for (code, fields, files, named) in cases {
        let project = Project::new(fields.clone(), &[("src/A.al", OK_CODEUNIT)]);
        for file in files {
            project.write(file, b"1");
        }
        let built = project.verify();
        let refused = built
            .diagnostics
            .iter()
            .any(|d| d.code == code && d.file == "app.json" && d.message.contains(named));
        if built.app.is_some() || !refused {
            wrong.push(format!("{code} {fields}: {:?}", built.diagnostics));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn resource_folders_have_alcs_limits() {
    const MB: u64 = 1024 * 1024;
    let check = |publisher: &str, files: &[(String, u64)]| -> Vec<&'static str> {
        let fields = json!({ "publisher": publisher, "resourceFolders": ["assets"] });
        let project = Project::new(fields, &[("src/A.al", "not AL")]);
        std::fs::create_dir(project.path().join("assets")).unwrap();
        for (name, size) in files {
            let file = std::fs::File::create(project.path().join("assets").join(name)).unwrap();
            file.set_len(*size).unwrap();
        }
        let mut codes: Vec<_> = project
            .verify()
            .diagnostics
            .iter()
            .map(|d| d.code)
            .collect();
        // The source does not parse, so that no case writes its files.
        codes.retain(|code| code.starts_with("AL0"));
        codes
    };
    let numbered = |count: usize, size: u64| -> Vec<(String, u64)> {
        (0..count).map(|at| (format!("{at}.bin"), size)).collect()
    };
    assert_eq!(check("P", &numbered(1, 0)), ["AL0866"]);
    assert_eq!(check("P", &numbered(1, 16 * MB)), [""; 0]);
    assert_eq!(check("P", &numbered(1, 16 * MB + 1)), ["AL0857"]);
    assert_eq!(check("P", &numbered(8, 16 * MB)), [""; 0]);
    assert_eq!(check("P", &numbered(9, 15 * MB)), ["AL0858"]);
    assert_eq!(check("P", &numbered(256, 1)), [""; 0]);
    assert_eq!(check("P", &numbered(257, 1)), ["AL0861"]);
    assert_eq!(check("microsoft", &numbered(257, 1)), [""; 0]);
    assert_eq!(check("Microsoft", &numbered(9, 17 * MB)), [""; 0]);
}

#[cfg(unix)]
#[test]
fn links_stay_inside_the_project() {
    use std::os::unix::fs::symlink;
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("o.txt"), "secret").unwrap();
    let project = |fields: Value| {
        let project = Project::new(fields, &[("src/A.al", OK_CODEUNIT), ("b/in.txt", "in")]);
        std::fs::create_dir(project.path().join("a")).unwrap();
        project
    };
    let refused = |project: &Project| {
        let built = project.verify();
        assert!(built.app.is_none());
        built.diagnostics.iter().any(|d| d.code == "ALN0108")
    };

    let inside = project(json!({ "resourceFolders": ["a"] }));
    symlink("../b/in.txt", inside.path().join("a/l.txt")).unwrap();
    assert_eq!(inside.build().text("resources/l.txt"), "in");

    let file = project(json!({ "resourceFolders": ["a"] }));
    symlink(outside.path().join("o.txt"), file.path().join("a/l.txt")).unwrap();
    assert!(refused(&file));

    let cycle = project(json!({ "resourceFolders": ["a"] }));
    symlink(".", cycle.path().join("a/loop")).unwrap();
    assert!(refused(&cycle));

    for field in [
        json!({ "resourceFolders": ["out"] }),
        json!({ "screenshots": ["out/o.txt"] }),
        json!({ "logo": "out/o.txt" }),
    ] {
        let linked = project(field);
        symlink(outside.path(), linked.path().join("out")).unwrap();
        assert!(refused(&linked));
    }
}

#[test]
fn a_feature_the_translation_file_does_not_follow_is_named() {
    let project = Project::new(
        json!({ "features": ["TranslationFile", "generatecaptions", "AllTranslationItems", "NoImplicitWith"] }),
        &[("src/A.al", OK_CODEUNIT)],
    );
    let built = project.verify();
    assert!(built.app.is_some());
    let warnings: Vec<_> = built
        .diagnostics
        .iter()
        .filter(|d| d.code == "ALN0109")
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].message.contains("'AllTranslationItems'"));
    assert_eq!(warnings[0].severity, al_emit::VerificationSeverity::Warning);
}

// Measured with alc 18.1.43.24897. The live differential also consumes these files.
#[test]
fn report_extension_resolves_dependency_anchors() {
    let base = Project::new(
        json!({"name":"Report Base"}),
        &[(
            "Base.al",
            include_str!("fixtures/report_dependency/Base.al"),
        )],
    );
    let extension = Project::new(
        json!({
            "id":"20000000-1111-2222-3333-123456789abc",
            "name":"Report Extension",
            "dependencies":[{
                "id":"10000000-1111-2222-3333-123456789abc",
                "name":"Report Base","publisher":"Test Publisher","version":"1.0.0.0"
            }]
        }),
        &[(
            "Extension.al",
            include_str!("fixtures/report_dependency/Extension.al"),
        )],
    );
    let missing = extension.verify();
    assert!(missing.app.is_none());
    assert!(missing.diagnostics.iter().any(|d| d.code == "ALN1007"));

    extension.write(".alpackages/base.app", &base.build().0);
    let symbols = extension.build().symbols();
    let report = &symbols["ReportExtensions"][0];
    assert_eq!(report["Columns"][0]["TypeDefinition"]["Name"], "Decimal");
    assert_eq!(report["Columns"][1]["TypeDefinition"]["Name"], "Code[20]");
    let items = &report["DataItems"];
    assert_eq!(items[0]["OwningDataItemName"], "Header");
    assert_eq!(items[0]["Indentation"], 1);
    assert_eq!(items[1]["OwningDataItemName"], "Detail");
    assert_eq!(items[1]["Indentation"], 2);
}
