//! A standard app containing generated AL. The ordinary build includes the
//! original AL files and must never serve as a fallback for this command.

mod backend;

use al_types::app_json::{AppJson, ProblemKind};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// A verified standard package containing generated AL that has been written to a new file.
#[derive(Debug)]
pub struct RuntimePackage {
    pub path: PathBuf,
    pub app_id: String,
    pub version: String,
    pub bytes: usize,
    pub bytecode_procedures: usize,
    /// Includes triggers and other routines that can retain AL expressions.
    pub typed_procedures: usize,
}

/// Safe to render in build logs. Keep manifest values and project paths out.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct RuntimeError {
    pub code: &'static str,
    message: String,
}

impl RuntimeError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn output_exists() -> Self {
        Self::new(
            "outputExists",
            "The output already exists. Choose a new .app path with --out.",
        )
    }

    fn write(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::AlreadyExists {
            return Self::output_exists();
        }
        Self::new(
            "writeFailed",
            format!("Cannot write the compiled app: {}", error.kind()),
        )
    }
}

/// Build locally, verify the generated package against the selected app, then
/// create the destination. An explicit output path is relative to the caller.
pub fn build_runtime_package(
    project: &Path,
    output: Option<&Path>,
) -> Result<RuntimePackage, RuntimeError> {
    build_runtime_package_with_options(project, output, false)
}

/// With `require_bytecode`, emit only if at least one procedure compiles to
/// instructions and no procedure or trigger needs typed AL control flow.
pub fn build_runtime_package_with_options(
    project: &Path,
    output: Option<&Path>,
    require_bytecode: bool,
) -> Result<RuntimePackage, RuntimeError> {
    // AppJson::load discards repeated keys. Check the same capped input as
    // pack-native, but never expose manifest content in compiled build logs.
    let text = crate::project::read_manifest_text(project).map_err(|_| {
        RuntimeError::new(
            "invalidManifest",
            "Cannot read app.json. Select an AL project with a valid JSON manifest.",
        )
    })?;
    let value = serde_json::from_str(&text).map_err(|error| {
        let code = crate::project::manifest_source_problem(&text, Some(&error))
            .map_or("ALN0100", |problem| problem.code);
        RuntimeError::new("invalidManifest", format!("Invalid app.json ({code})."))
    })?;
    let (app, problems) = AppJson::read(&value);
    if let Some(problem) = problems.iter().find(|p| p.kind == ProblemKind::Error) {
        let reason = match problem.path.as_str() {
            "id" => "id must be a non-empty GUID",
            "version" => "version must have four numeric parts",
            _ => "check the required fields and the declared runtime",
        };
        return Err(RuntimeError::new(
            "invalidManifest",
            format!("Invalid app.json ({}): {reason}.", problem.code),
        ));
    }

    if let Some(problem) = crate::project::manifest_source_problem(&text, None) {
        return Err(RuntimeError::new(
            "invalidManifest",
            format!("Invalid app.json ({}): duplicate property.", problem.code),
        ));
    }

    // Derive the default from normalized identity only. The publisher and
    // display name can contain separators and other platform-specific syntax.
    let path = if let Some(path) = output {
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
            || !output_parent(path).is_dir()
        {
            return Err(RuntimeError::new(
                "invalidOutput",
                "Choose a new .app file in an existing directory with --out.",
            ));
        }
        path.to_owned()
    } else {
        let dir = project.join("output");
        check_output_dir(&dir)?;
        // A failed strict build must not point users at a previous mixed
        // build of the same app version in the output folder.
        let mode = if require_bytecode {
            "bytecode"
        } else {
            "compiled"
        };
        dir.join(format!("{}_{}.{mode}.app", app.id, app.version))
    };
    match fs::symlink_metadata(&path) {
        Ok(_) => return Err(RuntimeError::output_exists()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(RuntimeError::write(e)),
    }

    let draft = backend::compile(project, &app, require_bytecode)
        .map_err(|message| RuntimeError::new("compiledEmissionFailed", message))?;
    let (bytes, bytecode_procedures, typed_procedures) = draft
        .verified(&app)
        .map_err(|message| RuntimeError::new("invalidArtifact", message))?;

    if output.is_none() {
        let dir = output_parent(&path);
        fs::create_dir_all(dir).map_err(RuntimeError::write)?;
        check_output_dir(dir)?;
    }
    persist_new(&path, &bytes)?;
    Ok(RuntimePackage {
        path,
        app_id: app.id,
        version: app.version,
        bytes: bytes.len(),
        bytecode_procedures,
        typed_procedures,
    })
}

fn output_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn check_output_dir(dir: &Path) -> Result<(), RuntimeError> {
    match fs::symlink_metadata(dir) {
        // A Windows junction can report itself as a directory. Confirm
        // that the destination is still immediately inside the project.
        Ok(meta) if meta.is_dir() => {
            let project = output_parent(dir)
                .canonicalize()
                .map_err(RuntimeError::write)?;
            if dir.canonicalize().map_err(RuntimeError::write)?.parent() == Some(&project) {
                return Ok(());
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        _ => {}
    }
    Err(RuntimeError::new(
        "invalidOutput",
        "The project's output must be a regular directory. Choose a new .app path with --out.",
    ))
}

// package::write_artifact_atomically replaces old builds. A compiled build
// must also preserve a file created while the backend was running.
fn persist_new(path: &Path, bytes: &[u8]) -> Result<(), RuntimeError> {
    let mut temp =
        tempfile::NamedTempFile::new_in(output_parent(path)).map_err(RuntimeError::write)?;
    temp.write_all(bytes).map_err(RuntimeError::write)?;
    temp.as_file().sync_all().map_err(RuntimeError::write)?;
    temp.persist_noclobber(path)
        .map_err(|e| RuntimeError::write(e.error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn final_write_never_replaces_an_existing_file_or_leaves_staging_files() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("destination");
        persist_new(&path, b"first").unwrap();
        assert_eq!(
            persist_new(&path, b"second").unwrap_err().code,
            "outputExists"
        );
        assert_eq!(fs::read(&path).unwrap(), b"first");
        assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 1);
    }
}
