//! Output and provenance shared by the compiler catalog generators.

use std::error::Error;
use std::io::Write;
use std::path::Path;

pub use al_semantic::toolchain::discover_extension_version;

pub fn property_counts(catalog: &serde_json::Value) -> Result<(usize, usize), Box<dyn Error>> {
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
    Ok((contexts.len(), properties))
}

pub fn check_builtin_export(types: &[al_semantic::BuiltinType]) -> Result<(), Box<dyn Error>> {
    if types.len() < 100
        || !types.iter().any(|ty| {
            ty.name == "TableClass" && ty.methods.iter().any(|method| method.name == "TestField")
        })
    {
        return Err("missing built-in types or Record.TestField".into());
    }
    Ok(())
}

pub fn persist_atomically(output: &Path, bytes: &[u8]) -> Result<(), Box<dyn Error>> {
    let parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    temporary.persist(output)?;
    Ok(())
}
