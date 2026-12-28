use super::*;
use al_runtime::interpreter::dispatch::{dispatch_call, DispatchCtx, INTERP_STACK_BYTES};
use al_runtime::{Eval, Value};
use al_source::file_index::FileIndex;
use al_symbols::app_inspect::{list_app_entries, read_app_entry};
use serde_json::json;
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

const ID: &str = "09694c9e-1dde-452a-b007-e732fa02c901";
const VERSION: &str = "1.0.0.0";

fn emit_with_options(
    project: &Path,
    app: &AppJson,
    strict: bool,
) -> Result<(Vec<u8>, usize, usize), String> {
    compile(project, app, strict)?.verified(app)
}

fn emit(project: &Path, original: &AppJson) -> Result<Vec<u8>, String> {
    emit_with_options(project, original, false).map(|(bytes, _, _)| bytes)
}

fn project(source: &str) -> (tempfile::TempDir, AppJson) {
    let dir = tempfile::tempdir().unwrap();
    let manifest = json!({
        "name": "Generated Test", "id": ID, "version": VERSION, "publisher": "Tests",
        "runtime": "17.0", "target": "Cloud", "platform": "28.0.0.0",
        "preprocessorSymbols": ["PRIVATE_BUILD_SWITCH"],
        "resourceExposurePolicy": {
            "allowDebugging": true, "allowDownloadingSource": true,
            "includeSourceInSymbolFile": true, "applyToDevExtension": false
        }
    });
    fs::write(dir.path().join("app.json"), manifest.to_string()).unwrap();
    fs::write(dir.path().join("PrivateFileName.al"), source).unwrap();
    let (mut app, problems) = AppJson::load(dir.path()).unwrap();
    assert!(!problems
        .iter()
        .any(|p| p.kind == al_types::app_json::ProblemKind::Error));
    app.source_repository_url = "https://example.invalid/PrivateRepo".into();
    app.source_commit = "PrivateCommit".into();
    app.build_by = "PrivateBuilder".into();
    app.build_url = "https://example.invalid/PrivateBuild".into();
    (dir, app)
}

fn inspect(bytes: &[u8], canaries: &[&str]) -> String {
    let files = list_app_entries(bytes).unwrap();
    assert!(files.has_source());
    assert!(!files.has_compiled_code());
    let mut programs = vec![];
    for entry in files.entries {
        let body = String::from_utf8(read_app_entry(bytes, &entry.name).unwrap()).unwrap();
        for canary in canaries {
            assert!(
                !entry.name.contains(canary) && !body.contains(canary),
                "found {canary} in {}",
                entry.name
            );
        }
        if entry.name.ends_with(".al") {
            assert!(body.starts_with(BANNER));
            programs.push(body);
        }
    }
    assert_eq!(programs.len(), 1);
    programs.remove(0)
}

#[test]
fn strips_omitted_branches_docs_paths_and_metadata_from_all_parts() {
    let source = "\u{feff}".to_owned()
        + r#"/// <summary>PrivateDocs</summary>
codeunit 50100 Probe
{
    procedure Score(Input: Integer): Integer
    var
        PrivateAmount: Integer;
    begin
#if PRIVATE_BUILD_SWITCH
        PrivateAmount := Input + 6; /* PrivateInline */
#else
        Error('PrivateInactive');
#endif
        exit(PrivateAmount);
    end;
}"#;
    let (dir, app) = project(&source);
    fs::write(dir.path().join("Hidden.al"), "// PrivateElsewhere").unwrap();
    let original = fs::read(dir.path().join("app.json")).unwrap();
    let bytes = emit(dir.path(), &app).unwrap();
    let generated = inspect(
        &bytes,
        &[
            "PrivateFileName",
            "PrivateDocs",
            "PrivateAmount",
            "PrivateInline",
            "PrivateInactive",
            "PrivateElsewhere",
            "PRIVATE_BUILD_SWITCH",
            "PrivateRepo",
            "PrivateCommit",
            "PrivateBuilder",
            "PrivateBuild",
        ],
    );
    assert!(generated.contains("while ") && generated.contains("case "));
    assert!(!generated.contains("#if"));
    assert_eq!(fs::read(dir.path().join("app.json")).unwrap(), original);
    assert_eq!(
        fs::read_to_string(dir.path().join("PrivateFileName.al")).unwrap(),
        source
    );
    assert!(app.resource_exposure_policy.allow_downloading_source);
}

#[test]
fn strict_mode_requires_instructions_for_every_routine_across_all_units() {
    let (dir, app) = project(
        "codeunit 50100 Probe { procedure Score(N: Integer): Integer begin exit(N * 5 + 3); end; }",
    );
    let (bytes, compiled, typed) = emit_with_options(dir.path(), &app, true).unwrap();
    assert_eq!((compiled, typed), (1, 0));
    assert!(inspect(&bytes, &["N * 5", "PrivateFileName"]).contains("array["));
    fs::write(dir.path().join("Second.al"),
        "page 50101 Example { PageType = Card; trigger OnOpenPage() begin Message('PrivateLiteral'); end; }").unwrap();
    let (_, compiled, typed) = emit_with_options(dir.path(), &app, false).unwrap();
    assert_eq!((compiled, typed), (1, 1));
    let err = emit_with_options(dir.path(), &app, true).unwrap_err();
    assert!(err.contains("bytecode-only") && !err.contains("Private"));
    let (dir, app) = project("codeunit 50100 Empty { }");
    assert!(emit_with_options(dir.path(), &app, true)
        .unwrap_err()
        .contains("at least one"));
}

#[test]
fn strict_card_archive_preserves_the_display_calls() {
    let (dir, app) = project(
        r#"codeunit 50100 Calc {
            procedure Score(N: Integer): Integer begin exit(N * 5 + 3); end;
            procedure Price(Amount: Decimal): Decimal begin exit(Amount * 2.0); end;
        }
        page 50101 P {
            PageType = Card;
            layout { area(Content) {
                field(Result; Engine.Score(/* PrivateNote */ 7)) {
                    Caption = 'Score', Comment = 'PrivateCaption';
                    ApplicationArea = All;
                }
                field(GrossAmount; Engine.Price(19.95)) { ApplicationArea = All; }
            } }
            var Engine: Codeunit Calc;
        }"#,
    );
    let (bytes, compiled, typed) = emit_with_options(dir.path(), &app, true).unwrap();
    assert_eq!((compiled, typed), (2, 0));
    let generated = inspect(
        &bytes,
        &[
            "PrivateFileName",
            "PrivateNote",
            "PrivateCaption",
            "N * 5",
            "Amount * 2.0",
        ],
    );
    assert!(generated.contains("Caption = 'Score';"));
    assert!(generated.contains("array["));
    let payload =
        String::from_utf8(read_app_entry(&bytes, "SymbolReference.json").unwrap()).unwrap();
    let symbols: serde_json::Value =
        serde_json::from_str(payload.trim_start_matches('\u{feff}')).unwrap();
    let fields = symbols["Pages"][0]["Controls"][0]["Controls"]
        .as_array()
        .unwrap();
    for (name, display) in [
        ("Result", "Engine.Score(7)"),
        ("GrossAmount", "Engine.Price(19.95)"),
    ] {
        assert!(generated.contains(display));
        let field = fields.iter().find(|field| field["Name"] == name).unwrap();
        let expressions: Vec<_> = field["Properties"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["Name"] == "SourceExpression")
            .map(|p| p["Value"].as_str().unwrap())
            .collect();
        assert_eq!(expressions, [display]);
    }
}

#[test]
fn translation_notes_never_reach_any_archive_part() {
    for source in [
        "codeunit 50100 Probe { procedure Say(): Text var Msg: Label 'OK', Comment = 'PrivateCanary', Locked = true; begin exit(Msg); end; }",
        "page 50100 Probe { PageType = Card; Caption = 'OK', cOmMeNt = 'PrivateCanary', Locked = true; }",
        "page 50100 Probe { PageType = Card; Caption = 'OK', Locked = true, Comment /*note*/ = 'PrivateCanary'; }",
    ] {
        let (dir, mut app) = project(source);
        app.features.push("TranslationFile".into());
        let body = inspect(&emit(dir.path(), &app).unwrap(), &["PrivateCanary", "/*note*/"]);
        assert!(body.contains("'OK'") && body.contains("Locked = true"));
    }
}

#[test]
fn opaque_case_labels_are_refused_but_signed_integers_work() {
    let source = "codeunit 50100 Probe { procedure Score(N: Integer): Integer begin case N of -(1 /* PrivateCanary */): exit(3); end; exit(4); end; }";
    let (dir, app) = project(source);
    assert!(emit(dir.path(), &app).is_err());
    let (dir, app) = project(&source.replace("-(1 /* PrivateCanary */)", "-1"));
    assert!(inspect(&emit(dir.path(), &app).unwrap(), &["PrivateCanary"]).contains("-1"));
}

#[test]
fn implicit_record_scopes_require_unambiguous_binding() {
    // Seed a local table symbol. Otherwise testing a page would also fail
    // ordinary dependency verification, independently of the binding check.
    let (symbols, _) =
        project("table 18 Customer { fields { field(1; PrivateName; Integer) { } } }");
    let manifest = symbols.path().join("app.json");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest)
            .unwrap()
            .replace(ID, "badb27a9-c801-4128-b642-1598d6aac540"),
    )
    .unwrap();
    let table =
        crate::project::build_app_from_project(symbols.path(), "1.0.0.0", "2026-01-01T00:00:00Z")
            .unwrap();
    for source in [
        "codeunit 50100 Probe { TableNo = Customer; trigger OnRun() var PrivateName: Integer; begin PrivateName := 7; end; }",
        "page 50100 Probe { PageType = Card; SourceTable = Customer; procedure Score() var PrivateName: Integer; begin PrivateName := 7; end; }",
    ] {
        let (dir, mut app) = project(source);
        let packages = dir.path().join(".alpackages");
        fs::create_dir(&packages).unwrap();
        fs::write(packages.join("Local.app"), &table.bytes).unwrap();
        assert!(emit(dir.path(), &app).unwrap_err().contains("NoImplicitWith"));
        app.features.push("NoImplicitWith".into());
        inspect(&emit(dir.path(), &app).unwrap(), &["PrivateName"]);
    }
    let (dir, mut app) = project("page 50100 Probe { PageType = Card; SourceTable = Customer; procedure Score(A: Decimal): Decimal begin exit(Round(A, 0.01)); end; }");
    let packages = dir.path().join(".alpackages");
    fs::create_dir(&packages).unwrap();
    fs::write(packages.join("Local.app"), &table.bytes).unwrap();
    assert!(emit_with_options(dir.path(), &app, true)
        .unwrap_err()
        .contains("NoImplicitWith"));
    app.features.push("NoImplicitWith".into());
    let (_, compiled, typed) = emit_with_options(dir.path(), &app, true).unwrap();
    assert_eq!((compiled, typed), (1, 0));
}

#[test]
fn invalid_declaration_and_expression_operators_are_refused() {
    for signature in [
        "Score(): Integer var X = Integer; begin exit(0); end;",
        "Score(X = Integer): Integer begin exit(X); end;",
        "Score() = Integer begin exit(0); end;",
        "Score(): Integer begin exit(1 $ 2); end;",
        "Score(): Boolean begin exit(!false); end;",
    ] {
        let (dir, app) = project(&format!("codeunit 50100 Probe {{ procedure {signature} }}"));
        assert!(emit(dir.path(), &app).is_err(), "{signature}");
    }
}

#[test]
fn refusal_never_packages_original_input_or_names_it_in_errors() {
    for source in ["", "// PrivateItem", "table 50101 PrivateItem { fields { } }",
        "codeunit 50100 PrivateItem { procedure Score(",
        "codeunit 50100 PrivateItem { procedure Score() begin for i := 0 to 8 do Message('PrivateItem'); end; }",
        "codeunit 50100 PrivateItem { procedure Score() begin #error PrivateItem\nend; }"] {
        let (dir, _) = project(source);
        let e = crate::runtime::build_runtime_package(dir.path(), None).unwrap_err();
        assert_eq!(e.code,"compiledEmissionFailed");
        assert!(!e.to_string().contains("Private"));
        assert!(!dir.path().join("output").exists());
    }
}

#[test]
fn never_copies_project_resources_or_weakens_old_policy() {
    let (dir, mut app) = project("codeunit 50100 Probe { procedure Hello() begin exit; end; }");
    app.resource_folders = Some(vec!["src".into()]);
    assert!(emit(dir.path(), &app).unwrap_err().contains("resources"));
    app.resource_folders = None;
    app.runtime = "9.0".into();
    assert!(emit(dir.path(), &app).unwrap_err().contains("10.0"));
    app.runtime = "17.0".into();
    fs::create_dir(dir.path().join("Translations")).unwrap();
    assert!(emit(dir.path(), &app).is_ok());
    fs::write(
        dir.path().join("Translations/customer.xlf"),
        "PrivateTranslation",
    )
    .unwrap();
    assert!(emit(dir.path(), &app).unwrap_err().contains("translations"));
}

#[test]
fn ordinary_packages_and_packages_with_extraneous_entries_are_refused() {
    let (dir, app) = project("codeunit 50100 Probe { procedure Hello() begin exit; end; }");
    let ordinary =
        crate::project::build_app_from_project(dir.path(), "1.0.0.0", "2026-01-01T00:00:00Z")
            .unwrap();
    let Draft { bytes, sources, .. } = compile(dir.path(), &app, false).unwrap();
    assert!(verify(&ordinary.bytes, ID, VERSION, &sources).is_err());
    assert!(verify(&bytes, ID, "1.0.0.1", &sources).is_err());
    assert!(verify(
        &bytes,
        "00000000-0000-0000-0000-000000000000",
        VERSION,
        &sources
    )
    .is_err());
    verify(&bytes, ID, VERSION, &sources).unwrap();
    assert!(verify(&bytes, ID, VERSION, &[]).is_err());
    let mut missing = sources.clone();
    missing.push(SourceFile::from_project_path(&unit_name(2), "missing"));
    assert!(verify(&bytes, ID, VERSION, &missing).is_err());
    let parts = list_app_entries(&bytes).unwrap().entries;
    let mut entries: Vec<_> = parts
        .iter()
        .map(|part| {
            (
                part.name.clone(),
                read_app_entry(&bytes, &part.name).unwrap(),
            )
        })
        .collect();
    entries.push(("SourceBackup.al".into(), b"private".to_vec()));
    let extra = crate::write_app_package(&entries, [1; 16]).unwrap();
    assert!(verify(&extra, ID, VERSION, &sources).is_err());
    entries.pop();
    let i = entries
        .iter()
        .position(|(path, _)| path.starts_with("src/"))
        .unwrap();
    let clean = entries[i].1.clone();
    for append in [false, true] {
        entries[i].1 = clean.clone();
        if append {
            entries[i].1.extend_from_slice(b"// PrivateSource");
        } else {
            entries[i].1[BANNER.len()] ^= 1;
        }
        let changed = crate::write_app_package(&entries, [3; 16]).unwrap();
        assert_eq!(
            verify(&changed, ID, VERSION, &sources).unwrap_err(),
            "Unexpected source content in compiled app."
        );
    }
    entries[i].1 = clean;
    let manifest = &mut entries
        .iter_mut()
        .find(|(name, _)| name == "NavxManifest.xml")
        .unwrap()
        .1;
    *manifest = String::from_utf8(manifest.clone())
        .unwrap()
        .replace("AllowDebugging=\"false\"", "AllowDebugging=\"true\"")
        .into_bytes();
    let insecure = crate::write_app_package(&entries, [2; 16]).unwrap();
    assert!(verify(&insecure, ID, VERSION, &sources).is_err());
}

fn execute(program: &str, args: &[i64]) -> Vec<i64> {
    let index = Arc::new(FileIndex::new());
    index.add_file("Probe.al".into(), program.into());
    let mut ctx = DispatchCtx::new_pure(index);
    ctx.deadline = Some(Instant::now() + Duration::from_secs(5));
    args.iter()
        .map(
            |n| match dispatch_call(Some("Probe"), "Score", vec![Value::Integer(*n)], &mut ctx) {
                Eval::Normal(Value::Integer(v)) | Eval::Exit(Value::Integer(v)) => v,
                result => panic!("Unexpected interpreter result: {result:?}"),
            },
        )
        .collect()
}

// Execute what came back out of the archive. Parsing alone cannot detect that
// the compiler jumped to the wrong loop, inverted a branch or lost an exit.
#[test]
fn generated_program_matches_the_original_and_an_independent_oracle() {
    std::thread::Builder::new()
        .stack_size(INTERP_STACK_BYTES)
        .spawn(|| {
            let src = r#"codeunit 50100 Probe {
          procedure Score(Input: Integer): Integer
          var PrivateTotal, PrivateIndex: Integer;
          begin
            PrivateIndex := 1;
            while PrivateIndex <= Input do begin
              if (PrivateIndex mod 2) = 0 then
                PrivateTotal := PrivateTotal + PrivateIndex * 2
              else
                PrivateTotal := PrivateTotal + PrivateIndex;
              PrivateIndex := PrivateIndex + 1;
            end;
            exit(PrivateTotal + 2);
          end;
        }"#;
            let (dir, app) = project(src);
            let result = inspect(
                &emit(dir.path(), &app).unwrap(),
                &["PrivateTotal", "PrivateIndex"],
            );
            let inputs = [-8, 0, 1, 2, 3, 7, 8, 9, 18, 31];
            assert!(result.contains("array[") && !result.contains(" mod 2"));
            let values: Vec<_> = inputs
                .iter()
                .map(|n| {
                    2 + (1..=*n)
                        .map(|i| if i % 2 == 0 { i * 2 } else { i })
                        .sum::<i64>()
                })
                .collect();
            assert_eq!(execute(src, &inputs), values);
            assert_eq!(execute(&result, &inputs), values);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn bytecode_executes_post_test_loops_and_integer_compound_assignments() {
    std::thread::Builder::new()
        .stack_size(INTERP_STACK_BYTES)
        .spawn(|| {
            let source = r#"codeunit 50100 Probe {
                procedure Score(Input: Integer): Integer
                var PrivateIndex, PrivateScore: Integer;
                begin
                    PrivateScore := 3;
                    repeat
                        PrivateIndex += 1;
                        PrivateScore *= 2;
                        PrivateScore -= PrivateIndex div 2;
                        if PrivateIndex = 7 then
                            exit(PrivateScore);
                    until PrivateIndex >= Input;
                    exit(PrivateScore + 1);
                end;
            }"#;
            let (dir, app) = project(source);
            let inputs = [-3, 0, 1, 2, 3, 4, 5, 6, 7, 8];
            // Always run at least once. The seventh iteration exits before the +1.
            let expected = [7, 7, 7, 12, 22, 41, 79, 154, 303, 303];
            assert_eq!(execute(source, &inputs), expected);
            let (bytes, compiled, typed) = emit_with_options(dir.path(), &app, true).unwrap();
            assert_eq!((compiled, typed), (1, 0));
            let generated = inspect(&bytes, &["PrivateIndex", "PrivateScore"]);
            assert_eq!(execute(&generated, &inputs), expected);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn counted_loop_archive_preserves_empty_ranges_last_values_and_nested_exit() {
    std::thread::Builder::new()
        .stack_size(INTERP_STACK_BYTES)
        .spawn(|| {
            // The three stmt.for.* server fixtures keep the start for an empty
            // range and the last visited value after a completed loop.
            let inputs: [i64; 7] = [-2, -1, 0, 1, 2, 3, 5];
            let ascending = inputs.map(|n| (n..=3).sum::<i64>() * 10 + n.max(3));
            let descending = inputs.map(|n| (3..=n).sum::<i64>() * 10 + n.min(3));
            let nested = inputs.map(|n| {
                if n > 2 {
                    return n;
                }
                let mut sum = 0;
                for i in n..=2 {
                    for j in (-1..=i).rev() {
                        if j == 1 {
                            return sum + 100;
                        }
                        sum += j;
                    }
                }
                sum + 2
            });
            for (body, expected) in [
                ("for PrivateI := Input to 3 do PrivateSum += PrivateI; exit(PrivateSum * 10 + PrivateI);", ascending),
                ("for PrivateI := Input downto 3 do PrivateSum += PrivateI; exit(PrivateSum * 10 + PrivateI);", descending),
                ("for PrivateI := Input to 2 do
                     for PrivateJ := PrivateI downto -1 do begin
                         if PrivateJ = 1 then exit(PrivateSum + 100);
                         PrivateSum += PrivateJ;
                     end;
                  exit(PrivateSum + PrivateI);", nested),
            ] {
                let src = format!(
                    "codeunit 50100 Probe {{
                         procedure Score(Input: Integer): Integer
                         var PrivateI, PrivateJ, PrivateSum: Integer;
                         begin {body} end;
                     }}"
                );
                let (dir, app) = project(&src);
                let (bytes, compiled, typed) = emit_with_options(dir.path(), &app, true).unwrap();
                assert_eq!((compiled, typed), (1, 0));
                let generated = inspect(&bytes, &["PrivateI", "PrivateJ", "PrivateSum"]);
                assert_eq!(execute(&generated, &inputs), expected, "{body}");
                assert_eq!(execute(&src, &inputs), expected, "{body}");
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn decimal_abs_executes_from_the_strict_archive_only() {
    std::thread::Builder::new()
        .stack_size(INTERP_STACK_BYTES)
        .spawn(|| {
            let decimal = |s: &str| Value::Decimal(s.parse().unwrap());
            for (expression, small, midpoint) in [
                ("Abs(Amount - Expected)", "0.00000000000000001", "1.005"),
                ("aBs(-Round(Abs(Amount - Expected), 0.01))", "0", "1.01"),
            ] {
                let source = format!("codeunit 89764 Example {{ procedure Delta(Amount: Decimal; Expected: Decimal): Decimal begin exit({expression}); end; }}");
                let (dir, app) = project(&source);
                let (_, compiled, typed) = emit_with_options(dir.path(), &app, false).unwrap();
                assert_eq!((compiled, typed), (0, 1));
                let (bytes, compiled, typed) = emit_with_options(dir.path(), &app, true).unwrap();
                assert_eq!((compiled, typed), (1, 0));
                let generated = inspect(&bytes, &["Amount - Expected"]);
                assert!(generated.contains(":= Abs("));
                for program in [&source, &generated] {
                    let index = Arc::new(FileIndex::new());
                    index.add_file("Example.al".into(), program.to_owned());
                    let mut ctx = DispatchCtx::new_pure(index);
                    ctx.deadline = Some(Instant::now() + Duration::from_secs(5));
                    for (a, b, expected) in [
                        ("4.75", "1.25", "3.5"),
                        ("1.25", "4.75", "3.5"),
                        ("2", "2", "0"),
                        ("-2147483648", "0", "2147483648"),
                        ("0", "0.00000000000000001", small),
                        ("0", "1.005", midpoint),
                    ] {
                        let args = vec![decimal(a), decimal(b)];
                        match dispatch_call(Some("Example"), "Delta", args, &mut ctx) {
                            Eval::Normal(v) | Eval::Exit(v) => assert_eq!(v, decimal(expected), "{expression}: {a}, {b}"),
                            result => panic!("Unexpected result for {expression}: {result:?}"),
                        }
                    }
                }
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn decimal_round_executes_from_the_strict_archive() {
    std::thread::Builder::new()
        .stack_size(INTERP_STACK_BYTES)
        .spawn(|| {
            let decimal = |value: &str| Value::Decimal(value.parse().unwrap());
            for (suffix, expected) in [
                ("0.01", ["1.01", "-1.01", "1", "-1.01"]),
                ("0.01, '='", ["1.01", "-1.01", "1", "-1.01"]),
                ("0.01, '<'", ["1", "-1", "1", "-1"]),
                ("0.01, '>'", ["1.01", "-1.01", "1.01", "-1.01"]),
                ("Round(Rate, 0.005)", ["1.01", "-1.01", "1", "-1.01"]),
            ] {
                let source = format!(
                    "codeunit 50100 Probe {{
                    procedure Score(Amount: Decimal; Rate: Decimal): Decimal
                    begin
                        // PrivateRoundingRule
                        exit(rOuNd(Amount * Rate, {suffix}));
                    end;
                }}"
                );
                let (dir, app) = project(&source);
                let (bytes, compiled, typed) = emit_with_options(dir.path(), &app, true).unwrap();
                assert_eq!((compiled, typed), (1, 0));
                let generated = inspect(&bytes, &["PrivateRoundingRule", "Amount * Rate"]);
                for program in [&source, &generated] {
                    let index = Arc::new(FileIndex::new());
                    index.add_file("Probe.al".into(), program.to_owned());
                    let mut ctx = DispatchCtx::new_pure(index);
                    ctx.deadline = Some(Instant::now() + Duration::from_secs(5));
                    for (input, want) in ["100.5", "-100.5", "100.4", "-100.6"]
                        .into_iter()
                        .zip(expected)
                    {
                        let args = vec![decimal(input), decimal("0.01")];
                        match dispatch_call(Some("Probe"), "Score", args, &mut ctx) {
                            Eval::Normal(v) | Eval::Exit(v) => {
                                assert_eq!(v, decimal(want), "{input} {suffix}")
                            }
                            result => panic!("Unexpected result for {input} {suffix}: {result:?}"),
                        }
                    }
                }
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn decimal_pricing_executes_from_the_strict_archive() {
    std::thread::Builder::new()
        .stack_size(INTERP_STACK_BYTES)
        .spawn(|| {
            let source = r#"codeunit 50100 Probe {
                procedure Score(Quantity: Decimal; UnitPrice: Decimal; Discount: Decimal): Decimal
                var PrivateNet: Decimal;
                begin
                    // PrivatePricingRule
                    PrivateNet := Quantity * UnitPrice * (1 - Discount / 100);
                    if PrivateNet < 0 then
                        exit(-PrivateNet);
                    exit(PrivateNet * 1.175);
                end;
            }"#;
            let cases = [
                (["3", "19.95", "20"], "56.259"),
                (["0", "123.45", "0"], "0"),
                (["1", "0.000001", "12.5"], "0.000001028125"),
                (["-2.5", "10.2", "10"], "22.95"),
                (["1", "90071992547409.93", "0"], "105834591243206.66775"),
                (["2", "123", "100"], "0"),
            ];
            let decimal = |value: &str| Value::Decimal(value.parse().unwrap());
            let check = |program: &str| {
                let index = Arc::new(FileIndex::new());
                index.add_file("Probe.al".into(), program.into());
                let mut ctx = DispatchCtx::new_pure(index);
                ctx.deadline = Some(Instant::now() + Duration::from_secs(5));
                for (args, expected) in cases {
                    let values = args.into_iter().map(decimal).collect();
                    match dispatch_call(Some("Probe"), "Score", values, &mut ctx) {
                        Eval::Normal(v) | Eval::Exit(v) => {
                            assert_eq!(v, decimal(expected), "{args:?}")
                        }
                        result => panic!("Unexpected result for {args:?}: {result:?}"),
                    }
                }
                let args = vec![
                    Value::Integer(50_000),
                    Value::Integer(50_000),
                    Value::Integer(0),
                ];
                match dispatch_call(Some("Probe"), "Score", args, &mut ctx) {
                    Eval::Normal(v) | Eval::Exit(v) => assert_eq!(v, decimal("2937500000")),
                    result => panic!("Unexpected result for Integer arguments: {result:?}"),
                }
            };
            check(source);
            let (dir, app) = project(source);
            let (bytes, compiled, typed) = emit_with_options(dir.path(), &app, true).unwrap();
            assert_eq!((compiled, typed), (1, 0));
            let program = inspect(
                &bytes,
                &[
                    "PrivatePricingRule",
                    "PrivateNet",
                    "Discount / 100",
                    " * 1.175",
                ],
            );
            assert!(program.contains("] of Decimal;"));
            check(&program);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn strict_case_executes_nested_arms_and_fallthrough_from_archive() {
    std::thread::Builder::new()
        .stack_size(INTERP_STACK_BYTES)
        .spawn(|| {
            let source = r#"codeunit 50100 Probe {
                procedure Score(Input: Integer): Integer
                var PrivateUnits: Integer;
                begin
                    PrivateUnits := 7;
                    case Input + 1 of
                        -1: exit(PrivateUnits);
                        2, 3: begin
                            case Input of
                                1: PrivateUnits := 14;
                                else PrivateUnits := 21;
                            end;
                        end;
                        else PrivateUnits := 0;
                    end;
                    case Input of
                        0: PrivateUnits := 9;
                    end;
                    exit(PrivateUnits);
                end;
            }"#;
            let (dir, app) = project(source);
            let (bytes, compiled, typed) = emit_with_options(dir.path(), &app, true).unwrap();
            assert_eq!((compiled, typed), (1, 0));
            let generated = inspect(&bytes, &["PrivateUnits"]);
            let input = [-2, -1, 0, 1, 2, 3];
            let expected = [7, 0, 9, 14, 21, 0];
            assert_eq!(execute(source, &input), expected);
            assert_eq!(execute(&generated, &input), expected);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn typed_control_flow_preserves_repeat_case_and_early_exit() {
    std::thread::Builder::new()
        .stack_size(INTERP_STACK_BYTES)
        .spawn(|| {
            let source = r#"codeunit 50100 Probe {
                procedure Score(Input: Integer): Integer
                var PrivateCount: Integer;
                begin
                    repeat
                        PrivateCount := PrivateCount + 1;
                        case Input of
                            0: exit(7);
                            1, 2: exit(PrivateCount + Input);
                            else Input := Input - 1;
                        end;
                    until PrivateCount = 4;
                    exit(9);
                end;
            }"#;
            let (dir, app) = project(source);
            let generated = inspect(&emit(dir.path(), &app).unwrap(), &["PrivateCount"]);
            let input = [-1, 0, 1, 2, 3, 4, 5, 6];
            let expected = [9, 7, 2, 3, 4, 5, 6, 9];
            assert_eq!(execute(source, &input), expected);
            assert_eq!(execute(&generated, &input), expected);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn strict_local_pricing_matches_integer_oracle() {
    std::thread::Builder::new()
        .stack_size(INTERP_STACK_BYTES)
        .spawn(|| {
            let source = include_str!("../../../tests/fixtures/strict-pricing/Probe.al");
            let (dir, app) = project(source);
            let (bytes, compiled, typed) = emit_with_options(dir.path(), &app, true).unwrap();
            assert_eq!((compiled, typed), (3, 0));
            let generated = inspect(&bytes, &["PrivateSubtotal", "Synthetic arithmetic"]);
            let decimal = |s: &str| Value::Decimal(s.parse().unwrap());
            for program in [source, &generated] {
                let index = Arc::new(FileIndex::new());
                index.add_file("Probe.al".into(), program.into());
                let mut ctx = DispatchCtx::new_pure(index);
                ctx.deadline = Some(Instant::now() + Duration::from_secs(5));
                for (qty, cents, discount) in [
                    (3, 1995, 20),
                    (-1, 20, 0),
                    (1, 20, 0),
                    (0, 93, 5),
                    (2, 123, 100),
                    (3, 101, 105),
                    (7, 137, 13),
                ] {
                    // Exact integer cents, including half-cent ties away from zero.
                    let scaled: i64 = qty * cents * (100 - discount).max(0) * 1175;
                    let want = (scaled.abs() + 50_000) / 100_000;
                    let sign = if scaled < 0 { "-" } else { "" };
                    let args = vec![
                        decimal(&qty.to_string()),
                        decimal(&format!("{}.{:02}", cents / 100, cents % 100)),
                        decimal(&discount.to_string()),
                    ];
                    match dispatch_call(Some("Probe"), "Score", args, &mut ctx) {
                        Eval::Normal(v) | Eval::Exit(v) => assert_eq!(
                            v,
                            decimal(&format!("{sign}{}.{:02}", want / 100, want % 100)),
                            "{qty} {cents} {discount}"
                        ),
                        result => panic!("Unexpected pricing result: {result:?}"),
                    }
                }
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn helper_frames_reset_on_back_edges_and_preserve_outer_operands() {
    std::thread::Builder::new()
        .stack_size(INTERP_STACK_BYTES)
        .spawn(|| {
            let source = "codeunit 50100 Probe {
            procedure Score(Input: Integer): Integer
            var I, S: Integer;
            begin
                while I < Input do begin
                    I += 1;
                    if Twice(I) > 2 then
                        S += I - Difference(Twice(I), I)
                    else
                        S += Difference(I, 0);
                end;
                exit(S + Input + Difference(0, Input));
            end;
            local procedure Twice(Input: Integer): Integer
            begin exit(Difference(Input, -Input)); end;
            local procedure Difference(Input: Integer; I: Integer): Integer
            var S: Integer;
            begin
                if Input = 4 then exit(9);
                S += Input;
                Input := 0;
                if S > 0 then exit(S - I);
            end;
        }";
            let (dir, app) = project(source);
            let (bytes, compiled, typed) = emit_with_options(dir.path(), &app, true).unwrap();
            assert_eq!((compiled, typed), (3, 0));
            let generated = inspect(&bytes, &["Difference(Twice", "S += Input"]);
            let inputs = [0, 1, 2, 3, 4, 5, 9];
            let expected: Vec<_> = inputs
                .iter()
                .map(|&n| {
                    let diff = |a, b| {
                        if a == 4 {
                            9
                        } else if a > 0 {
                            a - b
                        } else {
                            0
                        }
                    };
                    n + (1..=n)
                        .map(|i| {
                            let twice = diff(i, -i);
                            if twice > 2 {
                                i - diff(twice, i)
                            } else {
                                diff(i, 0)
                            }
                        })
                        .sum::<i64>()
                })
                .collect();
            assert_eq!(execute(&generated, &inputs), expected);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn numeric_boolean_literals_survive_typed_fallback() {
    std::thread::Builder::new()
        .stack_size(INTERP_STACK_BYTES)
        .spawn(|| {
            for ty in ["Integer", "Decimal"] {
                for locals in [false, true] {
                    let (params, vars, init) = if locals {
                        (
                            "",
                            r#"var "True", "False": TYPE;"#,
                            r#""True" := 7; "False" := 7;"#,
                        )
                    } else {
                        (r#""True": TYPE; "False": TYPE"#, "", "")
                    };
                    let source = format!(
                        r#"codeunit 50100 Probe {{
                    procedure Score({params}): TYPE {vars}
                    begin {init}
                        if TrUe = fAlSe then exit(1);
                        exit(0);
                    end;
                }}"#
                    )
                    .replace("TYPE", ty);
                    let (dir, app) = project(&source);
                    let (bytes, numeric, typed) =
                        emit_with_options(dir.path(), &app, false).unwrap();
                    let generated = inspect(&bytes, &[]);
                    let value = |v: i64| {
                        if ty == "Integer" {
                            Value::Integer(v)
                        } else {
                            Value::Decimal(v.into())
                        }
                    };
                    let check = |program: &str, expected| {
                        let index = Arc::new(FileIndex::new());
                        index.add_file("Probe.al".into(), program.to_owned());
                        let mut ctx = DispatchCtx::new_pure(index);
                        let args = if locals {
                            vec![]
                        } else {
                            vec![value(7), value(7)]
                        };
                        match dispatch_call(Some("Probe"), "Score", args, &mut ctx) {
                            Eval::Normal(v) | Eval::Exit(v) => {
                                assert_eq!(v, value(expected), "{ty}, locals={locals}, {program}")
                            }
                            other => panic!("unexpected result {other:?}"),
                        }
                    };
                    check(&source, 0);
                    check(&generated, 0);
                    assert_eq!((numeric, typed), (0, 1));
                    assert!(emit_with_options(dir.path(), &app, true).is_err());
                    let quoted = source.replace("TrUe = fAlSe", r#""TrUe" = "fAlSe""#);
                    let (dir, app) = project(&quoted);
                    let (bytes, numeric, typed) =
                        emit_with_options(dir.path(), &app, true).unwrap();
                    assert_eq!((numeric, typed), (1, 0));
                    check(&quoted, 1);
                    check(&inspect(&bytes, &[]), 1);
                }
            }
        })
        .unwrap()
        .join()
        .unwrap();
}
