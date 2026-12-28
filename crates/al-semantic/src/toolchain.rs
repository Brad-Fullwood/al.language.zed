//! Identify the Microsoft AL package that supplied a CodeAnalysis assembly.
//! Both the editor and the catalog generators must agree on the version.

use al_types::regular_file::read_regular_text_file;
use serde::Deserialize;
use std::path::Path;

const MANIFEST_LIMIT: u64 = 1 << 20;

/// A VS Code extension and a .NET tool can ship matching assemblies with
/// different package versions. Prefer the package that owns the compiler.
/// Never search arbitrary parents for a manifest belonging to another app.
pub fn discover_extension_version(code_analysis: &Path) -> Option<String> {
    let dir = code_analysis.parent()?;
    let package = if let Some(bin) = dir.ancestors().take(2).find(|d| d.ends_with("bin")) {
        bin.parent().and_then(vscode_extension_version)
    } else if dir.ends_with("any") && dir.ancestors().nth(2).is_some_and(|d| d.ends_with("tools")) {
        dir.ancestors().nth(3).and_then(nuget_package_version)
    } else {
        None
    };
    package.or_else(|| standalone_version(dir))
}

fn numeric_version(version: &str) -> bool {
    (2..=4).contains(&version.split('.').count())
        && version
            .split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn vscode_extension_version(dir: &Path) -> Option<String> {
    #[derive(Deserialize)]
    struct Extension {
        name: String,
        publisher: String,
        version: String,
    }

    let text = read_regular_text_file(&dir.join("package.json"), MANIFEST_LIMIT).ok()??;
    let ext: Extension = serde_json::from_str(&text).ok()?;
    (ext.name.eq_ignore_ascii_case("al")
        && ext.publisher.eq_ignore_ascii_case("ms-dynamics-smb")
        && numeric_version(&ext.version))
    .then_some(ext.version)
}

fn nuget_package_version(dir: &Path) -> Option<String> {
    #[derive(Deserialize)]
    struct Package {
        metadata: Metadata,
    }
    #[derive(Deserialize)]
    struct Metadata {
        id: String,
        version: String,
    }

    const ID: &str = "Microsoft.Dynamics.BusinessCentral.Development.Tools";
    let manifest = dir.join(format!("{ID}.nuspec"));
    let text = read_regular_text_file(&manifest, MANIFEST_LIMIT).ok()??;
    let package: Package = quick_xml::de::from_str(&text).ok()?;
    let Metadata { id, version } = package.metadata;
    (id.eq_ignore_ascii_case(ID) && numeric_version(&version)).then_some(version)
}

/// A copied tools directory can lack both package manifests. In the .NET
/// dependency manifest, require the active target to supply alc.dll and
/// CodeAnalysis at exactly the same build. Other targets may differ.
fn standalone_version(dir: &Path) -> Option<String> {
    let text = read_regular_text_file(&dir.join("alc.deps.json"), MANIFEST_LIMIT).ok()??;
    let deps: serde_json::Value = serde_json::from_str(&text).ok()?;
    let target = deps["targets"][deps["runtimeTarget"]["name"].as_str()?].as_object()?;
    let mut compilers = target.iter().filter_map(|(name, entry)| {
        let version = name.strip_prefix("alc/")?;
        entry["runtime"].get("alc.dll")?.as_object()?;
        Some(version)
    });
    let version = compilers.next()?;
    let mut assemblies = target.iter().filter_map(|(name, entry)| {
        name.strip_prefix("Microsoft.Dynamics.Nav.CodeAnalysis/")?;
        entry["runtime"]["Microsoft.Dynamics.Nav.CodeAnalysis.dll"]["fileVersion"].as_str()
    });
    (numeric_version(version)
        && compilers.next().is_none()
        && assemblies.next()? == version
        && assemblies.next().is_none())
    .then(|| version.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    /// `<ext>/bin/linux/Microsoft.Dynamics.Nav.CodeAnalysis.dll` alongside the
    /// extension manifest two levels up.
    fn vscode_layout(root: &Path, version: &str) -> PathBuf {
        let ext = root.join(format!("ms-dynamics-smb.al-{version}"));
        let bin = ext.join("bin").join("linux");
        fs::create_dir_all(&bin).unwrap();
        fs::write(
            ext.join("package.json"),
            format!(r#"{{"name":"al","publisher":"ms-dynamics-smb","version":"{version}"}}"#),
        )
        .unwrap();
        let dll = bin.join("Microsoft.Dynamics.Nav.CodeAnalysis.dll");
        fs::write(&dll, b"").unwrap();
        dll
    }

    /// `dotnet tool install microsoft.dynamics.businesscentral.development.tools`
    /// layout: no `package.json` anywhere, `.nuspec` above `tools/<tfm>/any`.
    fn dotnet_tool_layout(root: &Path, version: &str) -> PathBuf {
        let pkg = root
            .join(".store")
            .join("microsoft.dynamics.businesscentral.development.tools")
            .join(version)
            .join("microsoft.dynamics.businesscentral.development.tools")
            .join(version);
        let any = pkg.join("tools").join("net8.0").join("any");
        fs::create_dir_all(&any).unwrap();
        fs::write(
            pkg.join("Microsoft.Dynamics.BusinessCentral.Development.Tools.nuspec"),
            format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<package><metadata>\
                 <id>Microsoft.Dynamics.BusinessCentral.Development.Tools</id>\
                 <version>{version}</version></metadata></package>\n"
            ),
        )
        .unwrap();
        let dll = any.join("Microsoft.Dynamics.Nav.CodeAnalysis.dll");
        fs::write(&dll, b"").unwrap();
        dll
    }

    #[test]
    fn vscode_extension_layout_reports_the_extension_version() {
        let tmp = tempfile::tempdir().unwrap();
        let dll = vscode_layout(tmp.path(), "17.0.2273547");
        assert_eq!(
            discover_extension_version(&dll).as_deref(),
            Some("17.0.2273547")
        );
    }

    /// Regression: this layout previously fell through to "unknown", so
    /// `make check-record-methods` reported drift against a toolchain whose
    /// method catalog matched exactly.
    #[test]
    fn dotnet_tool_layout_reports_the_nuget_package_version() {
        let tmp = tempfile::tempdir().unwrap();
        let dll = dotnet_tool_layout(tmp.path(), "17.0.34.45391");
        assert_eq!(
            discover_extension_version(&dll).as_deref(),
            Some("17.0.34.45391")
        );
    }

    #[test]
    fn a_layout_with_neither_manifest_reports_no_version() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin").join("linux");
        fs::create_dir_all(&bin).unwrap();
        let dll = bin.join("Microsoft.Dynamics.Nav.CodeAnalysis.dll");
        fs::write(&dll, b"").unwrap();
        assert_eq!(discover_extension_version(&dll), None);
    }

    #[test]
    fn an_unrelated_package_json_does_not_supply_a_version() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(
            tmp.path().join("package.json"),
            r#"{"name":"some-other-tool","publisher":"contoso","version":"9.9.9"}"#,
        )
        .unwrap();
        let dll = bin.join("Microsoft.Dynamics.Nav.CodeAnalysis.dll");
        fs::write(&dll, b"").unwrap();
        assert_eq!(discover_extension_version(&dll), None);
    }

    #[test]
    fn the_nearest_manifest_wins_over_one_further_up() {
        let tmp = tempfile::tempdir().unwrap();
        // An outer nuspec must not shadow the extension manifest next to the DLL.
        fs::write(
            tmp.path().join("outer.nuspec"),
            "<package><metadata><version>1.0.0</version></metadata></package>",
        )
        .unwrap();
        let dll = vscode_layout(tmp.path(), "17.0.2273547");
        assert_eq!(
            discover_extension_version(&dll).as_deref(),
            Some("17.0.2273547")
        );
    }

    #[test]
    fn no_version_from_an_unrelated_or_broken_extension() {
        let tmp = tempfile::tempdir().unwrap();
        let dll = tmp
            .path()
            .join("bin/Microsoft.Dynamics.Nav.CodeAnalysis.dll");
        let path = tmp.path().join("package.json");
        for json in [
            r#"{"name":"al","publisher":"other","version":"18.1.2842859"}"#,
            r#"{"name":"another","publisher":"ms-dynamics-smb","version":"18.1.2842859"}"#,
            r#"{"name":"al","publisher":"ms-dynamics-smb","version":"../18.1.2842859"}"#,
            r#"{"name":"al","publisher":"ms-dynamics-smb","version":"18..2842859"}"#,
            r#"{"name":"al","publisher":"ms-dynamics-smb","version":12}"#,
            r#"{"name":"al","publisher":"ms-dynamics-smb","version":"18.1.2842859""#,
        ] {
            fs::write(&path, json).unwrap();
            assert_eq!(discover_extension_version(&dll), None, "{json}");
        }
    }

    #[test]
    fn broken_nuspec_cannot_stamp_the_catalog() {
        let tmp = tempfile::tempdir().unwrap();
        let dll = dotnet_tool_layout(tmp.path(), "17.0.34.45391");
        let manifest = dll
            .ancestors()
            .nth(4)
            .unwrap()
            .join("Microsoft.Dynamics.BusinessCentral.Development.Tools.nuspec");
        for xml in [
            "<package><metadata><id>Microsoft.Dynamics.BusinessCentral.Development.Tools</id></metadata></package>",
            "<package><metadata><id>Microsoft.Dynamics.BusinessCentral.Development.Tools</id><version>18.1.43.24897</version>",
            "<package><metadata><id>Other</id><version>18.1.43.24897</version></metadata></package>",
        ] {
            fs::write(&manifest, xml).unwrap();
            assert_eq!(discover_extension_version(&dll), None, "{xml}");
        }
    }
}
