//! Reads of project files with a size cap.

use std::io::Read;
use std::path::Path;

use crate::EmitError;

/// The largest resource file (report layout, add-in script, logo) a build
/// reads. Layouts and images in real projects are a few MiB, so this leaves
/// room for any of them and refuses an input that would fill memory.
pub(crate) const MAX_RESOURCE_FILE_BYTES: u64 = 100 * 1024 * 1024;

/// The bytes of the regular file at `path`, read up to `cap` bytes.
///
/// A path that is not a regular file is refused without a read that waits,
/// and a file larger than `cap` is refused after reading `cap + 1` bytes, so
/// a file that grows while it is read stops there. `what` names the file in
/// the error, such as "source file" or "report layout".
pub(crate) fn read_regular_file_capped(
    path: &Path,
    cap: u64,
    what: &str,
) -> Result<Vec<u8>, EmitError> {
    let file = al_types::regular_file::open_regular_file(path).ok_or_else(|| {
        EmitError::Project(format!(
            "reading {what} {}: not a readable regular file",
            path.display()
        ))
    })?;
    let mut bytes = Vec::new();
    file.take(cap + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            EmitError::Project(format!("reading {what} {}: {error}", path.display()))
        })?;
    if bytes.len() as u64 > cap {
        return Err(EmitError::Project(format!(
            "{what} {} is larger than the limit of {cap} bytes",
            path.display()
        )));
    }
    Ok(bytes)
}
