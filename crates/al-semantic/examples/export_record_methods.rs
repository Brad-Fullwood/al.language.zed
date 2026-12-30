//! Regenerate the checked-in Record method catalog from Microsoft's AL toolchain.
//!
//! Usage:
//! `cargo run -p al-semantic --features semantic --example export_record_methods -- \
//!   <Microsoft.Dynamics.Nav.CodeAnalysis.dll> <record_methods.json>`
//! `cargo run -p al-semantic --example export_record_methods -- --check-bundled`

use std::collections::BTreeSet;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::UNIX_EPOCH;

use al_semantic::{BuiltinType, SemanticBridge};

#[path = "support/toolchain.rs"]
mod toolchain;
use serde::Serialize;
use toolchain::{check_builtin_export, discover_extension_version, persist_atomically};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RecordMethodCatalog {
    source_type: &'static str,
    toolchain_version: String,
    methods: Vec<String>,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("record-method export failed: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (code_analysis, output) = match args.as_slice() {
        [flag] if flag == "--check-bundled" => {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"));
            let bundled = checked_builtins(&root.join("data/builtin_types.json"))?;
            return check_bundled(&root.join("../al-syntax/data"), bundled);
        }
        [dll, output] if dll != "--check-bundled" => (PathBuf::from(dll), PathBuf::from(output)),
        _ => {
            return Err(
                "usage: export_record_methods <Microsoft.Dynamics.Nav.CodeAnalysis.dll> \
                        <output.json> | --check-bundled"
                    .into(),
            )
        }
    };
    if !code_analysis.is_file() {
        return Err(format!(
            "CodeAnalysis assembly does not exist: {}",
            code_analysis.display()
        )
        .into());
    }

    let metadata = code_analysis.metadata()?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_secs());
    let toolchain_version =
        discover_extension_version(&code_analysis).unwrap_or_else(|| "unknown".to_string());
    let cache_version = format!(
        "record-method-catalog-{toolchain_version}-{}-{modified}",
        metadata.len()
    );

    let bridge = SemanticBridge::new(&code_analysis, &cache_version)?;
    let builtins = bridge.builtin_types_fresh().await?;
    let (bytes, count) = render_catalog(toolchain_version, &builtins)?;
    persist_atomically(&output, &bytes)?;
    eprintln!("wrote {count} Record methods to {}", output.display());
    Ok(())
}

// offline_builtins validates the embedded export. A stale executable must
// never certify a different file in the checkout.
fn checked_builtins(path: &Path) -> Result<(String, Vec<BuiltinType>), Box<dyn Error>> {
    if std::fs::read(path)? != include_bytes!("../data/builtin_types.json").as_slice() {
        return Err("builtin_types.json changed since this exporter was built".into());
    }
    al_semantic::cache::offline_builtins()
        .ok_or_else(|| "invalid bundled builtin_types.json".into())
}

// Release runners lack the Microsoft DLL. The pinned compiler export holds
// the same TableClass, so use the live exporter's serializer on those types.
fn check_bundled(
    data: &Path,
    (version, types): (String, Vec<BuiltinType>),
) -> Result<(), Box<dyn Error>> {
    check_builtin_export(&types)?;
    let properties: serde_json::Value =
        serde_json::from_slice(&std::fs::read(data.join("property_catalog.json"))?)?;
    if version.trim().is_empty()
        || version.trim().eq_ignore_ascii_case("unknown")
        || properties["toolchainVersion"].as_str() != Some(version.as_str())
    {
        return Err("built-in and property catalogs need the same known toolchain version".into());
    }
    toolchain::property_counts(&properties)?;
    let (expected, count) = render_catalog(version, &types)?;
    if std::fs::read(data.join("record_methods.json"))? != expected {
        return Err("record_methods.json differs from the bundled TableClass export".into());
    }
    eprintln!("verified {count} Record methods against the bundled compiler export");
    Ok(())
}

fn render_catalog(
    toolchain_version: String,
    builtins: &[BuiltinType],
) -> Result<(Vec<u8>, usize), Box<dyn Error>> {
    let table_class = builtins
        .iter()
        .find(|builtin| builtin.name.eq_ignore_ascii_case("TableClass"))
        .ok_or("Microsoft built-in catalog has no TableClass type")?;
    let methods: Vec<String> = table_class
        .methods
        .iter()
        .map(|method| method.name.trim())
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if methods.len() < 50 {
        return Err(format!(
            "TableClass catalog is implausibly small: {} unique methods",
            methods.len()
        )
        .into());
    }

    let catalog = RecordMethodCatalog {
        source_type: "TableClass",
        toolchain_version,
        methods,
    };
    let mut bytes = serde_json::to_vec_pretty(&catalog)?;
    bytes.push(b'\n');
    Ok((bytes, catalog.methods.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn builtins() -> (String, Vec<BuiltinType>) {
        checked_builtins(&Path::new(env!("CARGO_MANIFEST_DIR")).join("data/builtin_types.json"))
            .unwrap()
    }

    fn data_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../al-syntax/data")
    }

    #[test]
    fn bundled_export_reproduces_the_committed_bytes() {
        check_bundled(&data_dir(), builtins()).unwrap();
    }

    #[test]
    fn missing_incomplete_or_changed_compiler_data_is_refused() {
        let data = data_dir();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("builtin_types.json");
        assert!(checked_builtins(&path).is_err());
        fs::write(&path, "{}").unwrap();
        assert!(checked_builtins(&path).is_err());
        let (version, mut types) = builtins();
        let index = types.iter().position(|t| t.name == "TableClass").unwrap();
        let table = types[index].clone();
        assert!(check_bundled(&data, (version.clone(), vec![table.clone()])).is_err());
        types[index].methods.retain(|m| m.name != "TestField");
        assert!(check_bundled(&data, (version.clone(), types.clone())).is_err());
        types[index] = table;
        types[index].methods.retain(|m| m.name != "FindSet");
        let err = check_bundled(&data, (version, types)).unwrap_err();
        assert!(err.to_string().contains("record_methods.json differs"));
    }

    #[test]
    fn missing_malformed_or_stale_catalogs_are_never_rewritten() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path();
        let record = data.join("record_methods.json");
        let properties = data.join("property_catalog.json");
        fs::copy(data_dir().join("property_catalog.json"), &properties).unwrap();
        assert!(check_bundled(data, builtins()).is_err());
        assert!(!record.exists());
        fs::write(&record, "{").unwrap();
        assert!(check_bundled(data, builtins()).is_err());
        assert_eq!(fs::read(&record).unwrap(), b"{");
        fs::copy(data_dir().join("record_methods.json"), &record).unwrap();
        for invalid in ["{", "{}", r#"{"toolchainVersion":"0.0.1"}"#] {
            fs::write(&properties, invalid).unwrap();
            assert!(check_bundled(data, builtins()).is_err());
        }
        let (version, _) = builtins();
        let incomplete = serde_json::json!({"toolchainVersion": version, "contexts": {}});
        fs::write(&properties, incomplete.to_string()).unwrap();
        let err = check_bundled(data, builtins()).unwrap_err();
        assert!(err.to_string().contains("implausibly small"));
    }
}
