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

/// `fixtures/package/project` covers documentation comments, translations,
/// temporary records, profiles, request pages and entry names that need
/// encoding. `fixtures/package/alc.app` is what alc 18.0.43.1464 writes for it.
fn fixture() -> (Package, Package) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/package");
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
