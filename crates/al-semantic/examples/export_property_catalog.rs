//! Regenerate the checked-in property catalog from Microsoft's AL toolchain.
//!
//! Usage:
//! `cargo run -p al-semantic --features semantic --example export_property_catalog -- \
//!   <Microsoft.Dynamics.Nav.CodeAnalysis.dll> <property_catalog.json> [builtin_types.json]`
//!
//! The catalog lists, for each property table of the compiler's object
//! parser, the properties allowed there with their value type, value parser,
//! referenced object kind and enum options. Completion in a property list
//! reads it, so the language server needs no compiler for it.

use std::error::Error;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::UNIX_EPOCH;

use al_semantic::SemanticBridge;

#[path = "support/toolchain.rs"]
mod toolchain;
use toolchain::{discover_extension_version, persist_atomically};

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("property catalog export failed: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if !(2..=3).contains(&args.len()) {
        return Err(
            "usage: export_property_catalog <Microsoft.Dynamics.Nav.CodeAnalysis.dll> <output.json> [builtin_types.json]"
                .into(),
        );
    }
    let (code_analysis, output) = (PathBuf::from(&args[0]), PathBuf::from(&args[1]));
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
        "property-catalog-{toolchain_version}-{}-{modified}",
        metadata.len()
    );

    let bridge = SemanticBridge::new(&code_analysis, &cache_version)?;
    let catalog = bridge.property_catalog_fresh().await?;
    let contexts = catalog
        .get("contexts")
        .and_then(serde_json::Value::as_object)
        .ok_or("property catalog has no contexts")?;
    let properties: usize = contexts
        .values()
        .filter_map(serde_json::Value::as_array)
        .map(Vec::len)
        .sum();
    if contexts.len() < 20 || properties < 500 {
        return Err(format!(
            "property catalog is implausibly small: {} tables, {properties} properties",
            contexts.len()
        )
        .into());
    }

    if let Some(destination) = args.get(2) {
        if toolchain_version == "unknown" {
            return Err("cannot pin an unversioned built-in catalog".into());
        }
        let types = bridge.builtin_types_fresh().await?;
        if types.len() < 100
            || !types.iter().any(|ty| {
                ty.name == "TableClass"
                    && ty.methods.iter().any(|method| method.name == "TestField")
            })
        {
            return Err("missing built-in types or Record.TestField".into());
        }
        // Use the same serde types as the bridge cache. One entry per line
        // keeps compiler upgrades reviewable without expanding every argument.
        let mut data = format!(
            "{{\n  \"toolchainVersion\": {},\n  \"types\": [\n",
            serde_json::to_string(&toolchain_version)?
        );
        for (index, ty) in types.iter().enumerate() {
            if index > 0 {
                data.push_str(",\n");
            }
            data.push_str("    ");
            data.push_str(&serde_json::to_string(ty)?);
        }
        data.push_str("\n  ]\n}\n");
        persist_atomically(&PathBuf::from(destination), data.as_bytes())?;
        eprintln!("wrote {} built-in types", types.len());
    }

    let mut document = serde_json::Map::new();
    document.insert("source".into(), "ObjectParser".into());
    document.insert("toolchainVersion".into(), toolchain_version.into());
    document.insert("contexts".into(), catalog["contexts"].clone());
    document.insert("images".into(), catalog["images"].clone());
    for key in ["triggers", "attributes", "fieldTypes"] {
        let values = catalog
            .get(key)
            .filter(|v| !v.is_null())
            .ok_or_else(|| format!("compiler catalog has no {key}"))?;
        document.insert(key.into(), values.clone());
    }
    let mut bytes = serde_json::to_vec_pretty(&serde_json::Value::Object(document))?;
    bytes.push(b'\n');
    persist_atomically(&output, &bytes)?;
    eprintln!(
        "wrote {} property tables, {properties} properties to {}",
        contexts.len(),
        output.display()
    );
    Ok(())
}
