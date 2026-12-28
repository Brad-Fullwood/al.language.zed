//! Check object-local helper resolution across files through the packaged public API.
use al_symbols::app_inspect::{list_app_entries, read_app_entry};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::Command;

const UNITS: &str = r#"codeunit 50100 "Unit Counter" {
    // CounterCommentCanary
    procedure "Count Units"(Units: Integer): Integer
    var
        CounterLocalCanary: Integer;
    begin
        CounterLocalCanary := "aDjUsT"(Units);
        exit(CounterLocalCanary);
    end;
    local procedure Adjust(Counted: Integer): Integer
    begin
        exit(Counted + 37);
    end;
}"#;

const COST: &str = r#"codeunit 50101 "Cost Calculator" {
    /* CostCommentCanary */
    procedure Cost(Amount: Decimal): Decimal
    begin
        exit(ADJUST(Amount));
    end;
    local procedure "Adjust"(BaseAmount: Decimal): Decimal
    var
        CostLocalCanary: Decimal;
    begin
        CostLocalCanary := BaseAmount * 0.625;
        exit(CostLocalCanary);
    end;
}"#;

fn pack(root: &Path, destination: &str) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_al-explorer"))
        .current_dir(root)
        .env("PATH", "")
        .env("AL_TOOL_PATH", root.join("missing"))
        .args([
            "pack-compiled",
            "--require-bytecode",
            "--json",
            "--out",
            destination,
        ])
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["backend"], "native-compiled");
    assert_eq!(
        output.status.code(),
        Some(if report["success"] == true { 0 } else { 1 })
    );
    report
}

fn check_package(bytes: &[u8]) {
    let app = al_symbols::app_reader::read_app_bytes(bytes).unwrap();
    assert_eq!(app.objects.len(), 2);
    for (object, procedure, parameter, number) in [
        ("Unit Counter", "Count Units", "Units", "Integer"),
        ("Cost Calculator", "Cost", "Amount", "Decimal"),
    ] {
        let unit = app.objects.iter().find(|o| o.name == object).unwrap();
        assert_eq!(unit.methods.len(), 1, "unexpected API on {object}");
        let method = &unit.methods[0];
        assert_eq!(method.name, procedure);
        assert!(!method.is_local);
        assert_eq!(method.return_type.as_deref(), Some(number));
        assert_eq!(method.parameters.len(), 1);
        let input = &method.parameters[0];
        assert_eq!(input.name, parameter);
        assert_eq!(input.type_name, number);
        assert!(!input.is_var);
    }

    let mut generated = String::new();
    for entry in list_app_entries(bytes).unwrap().entries {
        let name = entry.name.to_ascii_lowercase();
        let data = read_app_entry(bytes, &entry.name).unwrap();
        let compact = String::from_utf8_lossy(&data)
            .split_whitespace()
            .collect::<String>()
            .replace('"', "")
            .to_ascii_lowercase();
        for marker in [
            "canary",
            "counted+37",
            "baseamount*0.625",
            "adjust(units)",
            "adjust(amount)",
        ] {
            assert!(
                !name.contains(marker) && !compact.contains(marker),
                "found {marker} in {name}"
            );
        }
        if name.ends_with(".al") {
            generated.push_str(&compact);
        }
    }
    for signature in [
        "procedurecountunits(units:integer):integer",
        "procedurecost(amount:decimal):decimal",
    ] {
        assert!(generated.contains(signature), "missing {signature}");
    }
}

#[test]
fn strict_helpers_stay_in_their_own_codeunit_across_files() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    fs::write(
        root.join("app.json"),
        json!({
            "id": "33d15963-b211-4211-90bb-a123bc965123", "version": "1.0.0.0",
            "name": "Scoped Arithmetic", "publisher": "Example", "target": "Cloud",
            "runtime": "17.0", "platform": "28.0.0.0", "features": ["NoImplicitWith"]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(root.join("A_CounterCanary.al"), UNITS).unwrap();
    fs::write(root.join("UnusedCanary.txt"), "UnusedContentCanary").unwrap();
    let cost = root.join("B_CostCanary.al");
    fs::write(&cost, COST).unwrap();
    let report = pack(root, "good.app");
    assert_eq!(report["success"], true, "{report}");
    assert_eq!(report["bytecodeProcedures"], 4);
    assert_eq!(report["typedProcedures"], 0);
    let path = root.join("good.app");
    let good = fs::read(&path).unwrap();
    check_package(&good);

    // A collision is checked before compilation. Also use a fresh destination
    // to prove the invalid second file itself prevents partial publication.
    for invalid in [
        COST.replace(r#"procedure "Adjust""#, "procedure Other"),
        COST.replace(
            "Cost(Amount: Decimal): Decimal",
            "Cost(Amount: Decimal): Decimal var Adjust: Decimal;",
        ),
        COST.replace(
            "CostLocalCanary :=",
            "Message('EffectCanary'); CostLocalCanary :=",
        ),
    ] {
        fs::write(&cost, invalid).unwrap();
        for (out, code) in [
            ("fresh.app", "compiledEmissionFailed"),
            ("good.app", "outputExists"),
        ] {
            let rejected = pack(root, out);
            assert_eq!(rejected["success"], false);
            assert_eq!(rejected["code"], code);
            assert!(rejected.get("appPath").is_none());
            assert!(!rejected.to_string().to_ascii_lowercase().contains("canary"));
            assert!(!root.join("fresh.app").exists());
            assert_eq!(fs::read(&path).unwrap(), good);
        }
    }
}
