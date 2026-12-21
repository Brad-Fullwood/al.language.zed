//! Regenerate the checked-in property catalog from Microsoft's AL toolchain.
//!
//! Usage:
//! `cargo run -p al-semantic --features semantic --example export_property_catalog -- \
//!   <Microsoft.Dynamics.Nav.CodeAnalysis.dll> <property_catalog.json>`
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
    let [code_analysis, output] = args.as_slice() else {
        return Err(
            "usage: export_property_catalog <Microsoft.Dynamics.Nav.CodeAnalysis.dll> <output.json>"
                .into(),
        );
    };
    let (code_analysis, output) = (PathBuf::from(code_analysis), PathBuf::from(output));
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

    let mut document = serde_json::Map::new();
    document.insert("source".into(), "ObjectParser".into());
    document.insert("toolchainVersion".into(), toolchain_version.into());
    document.insert("contexts".into(), catalog["contexts"].clone());
    document.insert("images".into(), catalog["images"].clone());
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
