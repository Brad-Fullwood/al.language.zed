//! Gives a project the AL source of Microsoft apps it already holds as
//! declarations only.
//!
//! A present package satisfies its dependency, so an ordinary download never
//! asks for it again. Here the same build comes from a source feed and takes
//! the place of the file, but only when the declarations of both are the same.
//! Localized apps share app ID and version with the worldwide app, so those
//! two alone do not show that the packages match.

use std::path::{Path, PathBuf};

use crate::app_reader::{declarations_stamp, read_app_manifest_file};
use crate::nuget::{AppDependency, NuGetClient, APPLICATION_APP_ID};
use crate::virtual_file::app_has_source;

/// One package in the project's folder that has no AL source.
#[derive(Debug)]
pub struct SourceUpgrade {
    pub name: String,
    pub path: PathBuf,
    /// Why the file stayed as it was.
    pub result: Result<(), String>,
}

/// Removes the staging folder on every way out, a cancelled download included.
struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl NuGetClient {
    /// Swap every Microsoft package in `folder` that has no AL source for the
    /// same build with source. `packages` in other folders are left alone, as
    /// other projects can share those.
    pub async fn add_source(&self, packages: &[PathBuf], folder: &Path) -> Vec<SourceUpgrade> {
        if !self.has_source_feed() {
            return Vec::new();
        }
        let wanted = declarations_only(packages, folder);
        if wanted.is_empty() {
            return Vec::new();
        }
        // Inside the project folder, so the final rename stays on one disk.
        let staging = Staging(folder.join(format!(
            ".al-source.{}.tmp",
            crate::temp_path::unique_token()
        )));
        let apps: Vec<_> = wanted
            .iter()
            .map(|(_, app, country)| (app.clone(), country.clone()))
            .collect();
        let downloads = self.download_source_builds(&apps, &staging.0).await;
        wanted
            .into_iter()
            .zip(downloads)
            .map(|((path, app, _), download)| SourceUpgrade {
                result: download
                    .map_err(|error| error.to_string())
                    .and_then(|with_source| swap(&with_source, &path)),
                name: app.name,
                path,
            })
            .collect()
    }
}

/// The Microsoft packages of `folder` without AL source, each with the country
/// its manifest names.
fn declarations_only(
    packages: &[PathBuf],
    folder: &Path,
) -> Vec<(PathBuf, AppDependency, Option<String>)> {
    packages
        .iter()
        .filter(|path| path.parent() == Some(folder))
        .filter_map(|path| {
            let manifest = read_app_manifest_file(path).ok()?;
            // `Application` has no objects, so no build of it has source.
            let candidate = manifest.publisher.eq_ignore_ascii_case("Microsoft")
                && !manifest.app_id.eq_ignore_ascii_case(APPLICATION_APP_ID)
                && !app_has_source(path).unwrap_or(true);
            candidate.then(|| {
                let country = country_of(&manifest.brief);
                let app = AppDependency {
                    id: manifest.app_id,
                    name: manifest.name,
                    publisher: manifest.publisher,
                    version: manifest.version,
                };
                (path.clone(), app, country)
            })
        })
        .collect()
}

/// `DE` from `Base Application (DE)`.
fn country_of(brief: &str) -> Option<String> {
    let (_, code) = brief.trim_end().strip_suffix(')')?.rsplit_once('(')?;
    let is_code = code.len() == 2 && code.bytes().all(|b| b.is_ascii_alphanumeric());
    is_code.then(|| code.to_ascii_uppercase())
}

fn swap(with_source: &Path, present: &Path) -> Result<(), String> {
    if !app_has_source(with_source).map_err(|error| error.to_string())? {
        return Err("the package on the source feed has no AL source".into());
    }
    let stamp = |path| declarations_stamp(path).map_err(|error| error.to_string());
    if stamp(with_source)? != stamp(present)? {
        return Err("its declarations differ from the build on the source feed".into());
    }
    std::fs::rename(with_source, present).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::country_of;

    #[test]
    fn the_country_comes_from_the_end_of_the_brief() {
        assert_eq!(country_of("Base Application (GB)").as_deref(), Some("GB"));
        assert_eq!(country_of("Base Application (W1)").as_deref(), Some("W1"));
        assert_eq!(country_of("Provides a set (of) things."), None);
        assert_eq!(country_of("Statistics (beta)"), None);
        assert_eq!(country_of(""), None);
    }
}
