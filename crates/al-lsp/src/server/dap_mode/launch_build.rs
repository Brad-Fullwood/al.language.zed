//! The package a debug launch builds and uploads.

use std::path::PathBuf;

use al_compile::BuildBackend;

/// The compiler a launch uses, or why the launch stops. Publish has the same
/// rule: a package only the native emitter has checked is uploaded on an
/// explicit choice.
fn launch_backend(
    use_official_compiler: Option<bool>,
    toolchain_found: bool,
    allow_unverified_native: bool,
) -> Result<BuildBackend, String> {
    let backend = BuildBackend::from_use_official_compiler(use_official_compiler, toolchain_found);
    let Some(level) = backend.verification_level() else {
        return Ok(backend);
    };
    if allow_unverified_native {
        return Ok(backend);
    }
    let cause = if BuildBackend::is_auto_fallback(use_official_compiler, toolchain_found) {
        "The Microsoft AL toolchain (alc) was not found"
    } else {
        "al.useOfficialCompiler is false"
    };
    Err(format!(
        "{cause}, so the native emitter would build the package ({level}) and Microsoft's \
         compiler would not check it. Install the AL toolchain or set al.useOfficialCompiler to \
         true to build with alc, or set \"allowUnverifiedNative\": true in the launch \
         configuration to publish the native package."
    ))
}

/// Build the project and return the compiler output.
///
/// The debug adapter is a separate process and cannot borrow the language
/// server's workspace, so this loads the project configuration itself.
/// `al_compile::build` still owns artifact choice, timeout and diagnostics.
pub async fn build_for_launch(
    project_root: PathBuf,
    allow_unverified_native: bool,
) -> Result<String, String> {
    let (config, project) = super::package_source::load_dap_project(&project_root)?;
    build_project(project_root, config, project, allow_unverified_native).await
}

async fn build_project(
    project_root: PathBuf,
    config: al_project::config::AlConfig,
    project: al_project::project::AlProject,
    allow_unverified_native: bool,
) -> Result<String, String> {
    let found = crate::toolchain::find_toolchain();
    let backend = launch_backend(
        config.use_official_compiler,
        found.is_ok(),
        allow_unverified_native,
    )?;
    if BuildBackend::is_auto_fallback(config.use_official_compiler, found.is_ok()) {
        tracing::info!("{}", BuildBackend::NATIVE_FALLBACK_NOTE);
    }
    let toolchain = if backend == BuildBackend::Alc {
        Some(found.map_err(|error| error.to_string())?)
    } else {
        None
    };
    let analyzers = config.effective_code_analyzers(&project_root);
    let result = al_compile::build(al_compile::BuildRequest {
        project_root: &project_root,
        backend,
        toolchain: toolchain.as_ref(),
        dependency_packages: Some(project.packages.as_slice()),
        package_cache: Some(project.packages_dir.as_path()),
        analyzers: Some(analyzers.as_slice()),
        config: al_compile::CompilationConfigOptions::from(&config),
    })
    .await
    .map_err(|error| error.to_string())?;
    if result.success {
        Ok(result.output)
    } else {
        Err(result.output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_native_launch_needs_the_explicit_choice() {
        let missing = launch_backend(None, false, false).unwrap_err();
        assert!(
            missing.contains("toolchain (alc) was not found"),
            "{missing}"
        );
        assert!(missing.contains("allowUnverifiedNative"), "{missing}");

        let forced = launch_backend(Some(false), true, false).unwrap_err();
        assert!(
            forced.contains("al.useOfficialCompiler is false"),
            "{forced}"
        );
        assert!(forced.contains("allowUnverifiedNative"), "{forced}");

        for setting in [None, Some(false)] {
            assert_eq!(
                launch_backend(setting, false, true),
                Ok(BuildBackend::Native)
            );
        }
        assert_eq!(launch_backend(None, true, false), Ok(BuildBackend::Alc));
        // The build itself reports the missing toolchain.
        assert_eq!(
            launch_backend(Some(true), false, false),
            Ok(BuildBackend::Alc)
        );
    }

    #[tokio::test]
    async fn a_refused_native_launch_writes_no_package() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.json"),
            r#"{"id":"11111111-1111-1111-1111-111111111111","name":"Launch","publisher":"Test",
                "version":"1.0.0.0","runtime":"15.0","idRanges":[{"from":50100,"to":50149}]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("Probe.Codeunit.al"),
            "codeunit 50100 Probe\n{\n}\n",
        )
        .unwrap();
        let build = |allow| {
            let project = al_project::project::find_project(dir.path()).unwrap();
            let config = al_project::config::AlConfig {
                use_official_compiler: Some(false),
                ..Default::default()
            };
            build_project(dir.path().to_path_buf(), config, project, allow)
        };
        let package = || al_compile::find_app_file(dir.path()).unwrap();

        build(false).await.unwrap_err();
        assert_eq!(package(), None);

        build(true).await.unwrap();
        assert!(package().is_some());
    }
}
