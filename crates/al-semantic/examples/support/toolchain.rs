//! Output and provenance shared by the compiler catalog generators.

use std::error::Error;
use std::io::Write;
use std::path::Path;

pub use al_semantic::toolchain::discover_extension_version;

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
