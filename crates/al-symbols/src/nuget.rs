//! NuGet v3 client for downloading AL symbol packages.
//!
//! BC NuGet packages follow the pattern:
//! - Package ID: `{publisher}.{name}.symbols.{app_id}` (lowercase, spaces→dots)
//! - Microsoft's source feeds use the same ID without `.symbols`
//! - The `.nupkg` is a ZIP containing the `.app` file

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tracing::{debug, info, warn};

const MAX_NUPKG_BYTES: u64 = 200 * 1024 * 1024;
const MAX_METADATA_BYTES: u64 = 16 * 1024 * 1024;
const MAX_DOWNLOAD_ATTEMPTS: usize = 3;

#[derive(Debug, Error)]
pub enum NuGetError {
    /// The URL in the error has no user information, query or fragment.
    #[error("HTTP request failed: {0}")]
    Http(reqwest::Error),
    #[error("NuGet service index missing PackageBaseAddress resource")]
    NoBaseAddress,
    #[error("No versions found for package {0}")]
    NoVersions(String),
    #[error("Version {version} not found for package {id}")]
    VersionNotFound { id: String, version: String },
    #[error("No .app file found in nupkg")]
    NoAppInNupkg,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("ZIP error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("Downloaded package contains an invalid .app: {0}")]
    InvalidApp(#[from] super::app_reader::AppReaderError),
    #[error(
        "Downloaded .app identity/version mismatch: requested id {expected_id} version {expected_version}, got id {actual_id} version {actual_version}"
    )]
    PackageIdentityMismatch {
        expected_id: String,
        expected_version: String,
        actual_id: String,
        actual_version: String,
    },
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("NuGet client state lock '{0}' is poisoned")]
    StatePoisoned(&'static str),
    #[error("No usable NuGet feed: every configured feed was refused ({0})")]
    NoAcceptableFeed(String),
}

impl From<reqwest::Error> for NuGetError {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(al_bc::launch::reqwest_error_for_log(error))
    }
}

impl NuGetError {
    /// The error for a log line. A JSON error gives its kind and position, as
    /// serde's text quotes values from the feed's answer.
    pub fn log_text(&self) -> String {
        match self {
            Self::Json(error) => format!(
                "JSON parse error: {}",
                crate::oauth::json_error_position(error)
            ),
            other => other.to_string(),
        }
    }
}

/// A feed or package URL for a log line or an error message.
fn shown(url: &str) -> String {
    al_bc::launch::url_for_log(url)
}

#[derive(Debug, Clone)]
pub struct PackageRef {
    /// NuGet package ID (e.g., "microsoft.application.symbols.437dbf0e-84ff-417a-965d-ed2bb9650972")
    pub id: String,
    /// The ID on a feed that holds AL source: `id` without `.symbols`. `None`
    /// for an app Microsoft did not publish, as those feeds do not have it.
    pub source_id: Option<String>,
    /// Desired version (e.g., "24.0.12345.0"), or None for latest.
    pub version: Option<String>,
    pub display_name: String,
    pub app_id: String,
}

impl PackageRef {
    /// The ID to ask `feed` for, or `None` when the feed cannot have the app.
    fn id_on(&self, feed: &NuGetFeed) -> Option<&str> {
        if feed.microsoft_source {
            self.source_id.as_deref()
        } else {
            Some(&self.id)
        }
    }
}

#[derive(Debug, Clone)]
pub struct NuGetFeed {
    pub index_url: String,
    /// The feed holds Microsoft's apps with their AL source, under IDs without
    /// `.symbols`. It answers a `.symbols` ID with 404.
    pub microsoft_source: bool,
}

impl Default for NuGetFeed {
    fn default() -> Self {
        Self {
            index_url: "https://api.nuget.org/v3/index.json".to_string(),
            microsoft_source: false,
        }
    }
}

pub use al_types::AppDependency;

/// Well-known BC core package GUIDs that use special naming on the MSSymbols feed.
pub(crate) const APPLICATION_APP_ID: &str = "c1335042-3002-4257-bf8a-75c898ccb1b8";
const BASE_APPLICATION_APP_ID: &str = "437dbf0e-84ff-417a-965d-ed2bb9650972";
const BUSINESS_FOUNDATION_APP_ID: &str = "f3552374-a1f2-4356-848e-196002525837";
const SYSTEM_APPLICATION_APP_ID: &str = "63ca2fa4-4f03-4f2b-a480-172fef340d3f";
const SYSTEM_APP_ID: &str = "8874ed3a-0643-4247-9ced-7a7002f7135d";

/// Resolve app.json dependencies into NuGet PackageRefs.
///
/// BC NuGet package IDs follow the pattern:
/// - Core Microsoft packages have fixed names (no GUID or special casing)
/// - Other packages: `{Publisher}.{AppName}.symbols.{AppId}` (spaces removed, lowercase)
///
/// `country` follows `al.symbolsCountryRegion` (BC 2026 W1).
///
/// Localized apps (Application, Base Application) ship country-specific
/// packages on the MSSymbols feed — e.g. `Microsoft.Application.DE.symbols`.
/// `"w1"` (worldwide) and `None` resolve to the unsuffixed W1 packages.
/// Platform/System packages are country-invariant.
pub fn resolve_dependencies(deps: &[AppDependency], country: Option<&str>) -> Vec<PackageRef> {
    let cc = country
        .map(str::trim)
        .filter(|c| !c.is_empty() && !c.eq_ignore_ascii_case("w1"))
        .map(str::to_uppercase);
    deps.iter()
        .map(|dep| PackageRef {
            id: resolve_package_id(dep, cc.as_deref(), ".symbols"),
            source_id: dep
                .publisher
                .eq_ignore_ascii_case("Microsoft")
                .then(|| resolve_package_id(dep, cc.as_deref(), "")),
            version: Some(dep.version.clone()),
            display_name: dep.name.clone(),
            app_id: dep.id.clone(),
        })
        .collect()
}

/// Resolve a single dependency to its NuGet package ID. `kind` is `.symbols`,
/// or empty for the ID on a source feed.
///
/// The core BC packages have hardcoded names because Microsoft's MSSymbols feed
/// uses inconsistent naming:
/// - Application (Base App): `Microsoft.Application.symbols` (no GUID)
/// - System Application: `Microsoft.SystemApplication.symbols.{guid}` (no space, with GUID)
/// - System (Platform): `Microsoft.Platform.symbols` (no GUID, different name)
fn resolve_package_id(dep: &AppDependency, country: Option<&str>, kind: &str) -> String {
    let id_lower = dep.id.to_lowercase();

    // These were found empirically — Microsoft is inconsistent about GUID inclusion.
    match id_lower.as_str() {
        APPLICATION_APP_ID => match country {
            Some(cc) => format!("Microsoft.Application.{cc}{kind}"),
            None => format!("Microsoft.Application{kind}"),
        },
        BASE_APPLICATION_APP_ID => match country {
            Some(cc) => format!("Microsoft.BaseApplication.{cc}{kind}.{BASE_APPLICATION_APP_ID}"),
            None => format!("Microsoft.BaseApplication{kind}.{BASE_APPLICATION_APP_ID}"),
        },
        BUSINESS_FOUNDATION_APP_ID => {
            format!("Microsoft.BusinessFoundation{kind}.{BUSINESS_FOUNDATION_APP_ID}")
        }
        SYSTEM_APPLICATION_APP_ID => {
            format!("Microsoft.SystemApplication{kind}.{SYSTEM_APPLICATION_APP_ID}")
        }
        SYSTEM_APP_ID => format!("Microsoft.Platform{kind}"),
        // General pattern: {Publisher}.{AppName}.symbols.{AppId}
        // Spaces are removed (not replaced with dots) to match ADO feed convention
        _ => format!(
            "{}.{}{kind}.{id_lower}",
            dep.publisher.replace(' ', ""),
            dep.name.replace(' ', ""),
        ),
    }
}

#[derive(Debug, serde::Deserialize)]
struct ServiceIndex {
    resources: Vec<ServiceResource>,
}

#[derive(Debug, serde::Deserialize)]
struct ServiceResource {
    #[serde(rename = "@id")]
    id: String,
    #[serde(rename = "@type")]
    resource_type: String,
}

#[derive(Debug, serde::Deserialize)]
struct VersionIndex {
    versions: Vec<String>,
}

type DownloadCacheKey = (PathBuf, String, Option<String>);

pub struct NuGetClient {
    client: reqwest::Client,
    feeds: Vec<NuGetFeed>,
    base_address_cache: Mutex<HashMap<String, String>>,
    /// Per-package download mutexes. Two concurrent downloads of the SAME
    /// package id will serialise on the same `tokio::sync::Mutex`, so the
    /// second observer hits the on-disk artefact written by the first and
    /// skips the network round-trip. Downloads of DIFFERENT packages still
    /// run concurrently up to the `download_all` semaphore.
    package_locks: Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    /// Successful downloads keyed by destination + package identity/version.
    /// This is what turns the per-package mutex into true request de-duplication:
    /// waiters reuse the first completed artifact instead of downloading again.
    completed_downloads: Mutex<HashMap<DownloadCacheKey, PathBuf>>,
    /// `al.symbolsCountryRegion` — selects localized core packages
    /// (e.g. `Microsoft.Application.DE.symbols`). None/"w1" = worldwide.
    country: Option<String>,
}

/// Whether a feed URL may be requested.
///
/// https, or http to a loopback host for a feed served on the developer's own
/// machine. Anything else is refused before the first request: a feed URL from
/// a project file is a place the machine connects to on the project's say-so,
/// and a plain-http feed on the local network both reaches hosts an attacker
/// cannot and returns the object names, procedure names and documentation an
/// agent later reads back as if they were Microsoft's.
#[must_use]
pub fn is_acceptable_feed_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return false;
    };
    match parsed.scheme() {
        "https" => true,
        "http" => parsed.host_str().is_some_and(|host| {
            host.eq_ignore_ascii_case("localhost")
                || host
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|address| address.is_loopback())
        }),
        _ => false,
    }
}

/// A package can be hundreds of MB once unpacked, so few are held at a time.
const MAX_CONCURRENT_DOWNLOADS: usize = 4;

impl NuGetClient {
    pub fn new(feeds: Vec<NuGetFeed>) -> Result<Self, NuGetError> {
        let (feeds, refused): (Vec<NuGetFeed>, Vec<NuGetFeed>) = feeds
            .into_iter()
            .partition(|feed| is_acceptable_feed_url(&feed.index_url));
        if !refused.is_empty() {
            warn!(
                feeds = ?refused.iter().map(|feed| shown(&feed.index_url)).collect::<Vec<_>>(),
                "Refusing NuGet feeds that are neither https nor http to loopback"
            );
        }
        // An empty list on the way in is a caller that has no feeds to offer,
        // which is not the same as every feed being refused.
        if feeds.is_empty() && !refused.is_empty() {
            return Err(NuGetError::NoAcceptableFeed(
                refused
                    .iter()
                    .map(|feed| shown(&feed.index_url))
                    .collect::<Vec<_>>()
                    .join(", "),
            ));
        }
        let client = reqwest::Client::builder()
            .timeout(crate::retry::ATTEMPT_LIMIT)
            .build()?;
        Ok(Self {
            client,
            feeds,
            base_address_cache: Mutex::new(HashMap::new()),
            package_locks: Mutex::new(HashMap::new()),
            completed_downloads: Mutex::new(HashMap::new()),
            country: None,
        })
    }

    /// Select the symbols country/region (`al.symbolsCountryRegion` parity).
    pub fn with_country(mut self, country: Option<String>) -> Self {
        self.country = country;
        self
    }

    fn lock_for(&self, pkg_id: &str) -> Result<std::sync::Arc<tokio::sync::Mutex<()>>, NuGetError> {
        let key = pkg_id.to_lowercase();
        let mut map = self
            .package_locks
            .lock()
            .map_err(|_| NuGetError::StatePoisoned("package locks"))?;
        if let Some(existing) = map.get(&key) {
            return Ok(existing.clone());
        }
        let new_lock = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        map.insert(key, new_lock.clone());
        Ok(new_lock)
    }

    /// Download a single package, trying each feed in order until one succeeds.
    ///
    /// Returns the path to the extracted .app file.
    pub async fn download(&self, pkg: &PackageRef, dest: &Path) -> Result<PathBuf, NuGetError> {
        let deadline = tokio::time::Instant::now() + crate::DOWNLOAD_LIMIT;
        crate::within_download_deadline(deadline, self.download_inner(pkg, dest)).await?
    }

    async fn download_inner(&self, pkg: &PackageRef, dest: &Path) -> Result<PathBuf, NuGetError> {
        // Serialise concurrent downloads of the SAME package id. If two
        // callers race on `Foo.symbols.<guid>`, only the first hits the
        // network; the second observes the on-disk artefact written by
        // the tempfile+rename below and short-circuits.
        let lock = self.lock_for(&pkg.id)?;
        let _serial = lock.lock().await;
        crate::retry::check_deadline()?;

        let completion_key = (
            dest.to_path_buf(),
            pkg.id.to_lowercase(),
            pkg.version.clone(),
        );
        let completed = self
            .completed_downloads
            .lock()
            .map_err(|_| NuGetError::StatePoisoned("completed downloads"))?
            .get(&completion_key)
            .cloned();
        if let Some(path) = completed {
            if nuget_manifest_satisfies(&path, pkg) {
                debug!(package = %pkg.display_name, path = %path.display(), "Reusing completed NuGet package download");
                return Ok(path);
            }
            self.completed_downloads
                .lock()
                .map_err(|_| NuGetError::StatePoisoned("completed downloads"))?
                .remove(&completion_key);
        }

        let mut last_err = None;
        for feed in &self.feeds {
            let Some(id) = pkg.id_on(feed) else { continue };
            match download(
                &self.client,
                &self.base_address_cache,
                feed,
                id,
                pkg,
                dest,
                false,
            )
            .await
            {
                Ok(path) => {
                    self.completed_downloads
                        .lock()
                        .map_err(|_| NuGetError::StatePoisoned("completed downloads"))?
                        .insert(completion_key, path.clone());
                    return Ok(path);
                }
                Err(e) => {
                    tracing::debug!(feed = %shown(&feed.index_url), error = %e.log_text(), "Feed failed, trying next");
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or(NuGetError::NoBaseAddress))
    }

    pub(crate) fn has_source_feed(&self) -> bool {
        self.feeds.iter().any(|feed| feed.microsoft_source)
    }

    /// Download the exact build of each app, for its country, from the feeds
    /// that hold AL source. One result per app, in order.
    pub(crate) async fn download_source_builds(
        &self,
        apps: &[(AppDependency, Option<String>)],
        dest: &Path,
    ) -> Vec<Result<PathBuf, NuGetError>> {
        let deadline = tokio::time::Instant::now() + crate::DOWNLOAD_LIMIT;
        let semaphore = &tokio::sync::Semaphore::new(MAX_CONCURRENT_DOWNLOADS);
        let downloads = apps.iter().map(|(app, country)| async move {
            let country = country.as_deref().or(self.country.as_deref());
            let pkg = resolve_dependencies(std::slice::from_ref(app), country).remove(0);
            let (http, bases) = (&self.client, &self.base_address_cache);
            crate::within_download_deadline(deadline, async {
                let _permit = semaphore
                    .acquire()
                    .await
                    .expect("the download semaphore is never closed");
                let mut last = NuGetError::NoBaseAddress;
                for feed in self.feeds.iter().filter(|feed| feed.microsoft_source) {
                    let Some(id) = pkg.id_on(feed) else { continue };
                    match download(http, bases, feed, id, &pkg, dest, true).await {
                        Ok(path) => return Ok(path),
                        Err(error) => last = error,
                    }
                }
                Err(last)
            })
            .await?
        });
        futures::future::join_all(downloads).await
    }

    /// Download all dependencies concurrently, trying each feed in order for each package.
    ///
    /// Downloads run concurrently, limited to `MAX_CONCURRENT_DOWNLOADS`
    /// permits to avoid overwhelming the NuGet feed (and consuming hundreds of
    /// MB of RAM on workspaces with many BC dependencies). Returns one result
    /// per dependency in the same order as the input slice.
    pub async fn download_all(
        &self,
        deps: &[AppDependency],
        dest: &Path,
    ) -> Vec<Result<PathBuf, NuGetError>> {
        let deadline = tokio::time::Instant::now() + crate::DOWNLOAD_LIMIT;
        let refs = resolve_dependencies(deps, self.country.as_deref());
        let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DOWNLOADS));
        let futures = refs.iter().map(|pkg_ref| {
            let sem = std::sync::Arc::clone(&semaphore);
            async move {
                crate::within_download_deadline(deadline, async {
                    let _permit = sem
                        .acquire()
                        .await
                        .expect("download_all semaphore is never closed");
                    self.download_inner(pkg_ref, dest).await
                })
                .await?
            }
        });
        futures::future::join_all(futures).await
    }
}

/// Download a single package from a NuGet feed and extract the .app file.
///
/// Returns the path to the extracted .app file.
async fn download(
    client: &reqwest::Client,
    cache: &Mutex<HashMap<String, String>>,
    feed: &NuGetFeed,
    id: &str,
    pkg: &PackageRef,
    dest: &Path,
    exact: bool,
) -> Result<PathBuf, NuGetError> {
    let cached = {
        let guard = cache
            .lock()
            .map_err(|_| NuGetError::StatePoisoned("base address cache"))?;
        guard.get(&feed.index_url).cloned()
    };
    let base_url = if let Some(url) = cached {
        debug!(feed = %shown(&feed.index_url), "Using cached PackageBaseAddress");
        url
    } else {
        let url = get_package_base_address(client, &feed.index_url).await?;
        cache
            .lock()
            .map_err(|_| NuGetError::StatePoisoned("base address cache"))?
            .insert(feed.index_url.clone(), url.clone());
        url
    };

    let id_lower = id.to_lowercase();

    let version_url = format!("{}{}/index.json", base_url, id_lower);
    debug!(url = %shown(&version_url), "Fetching version index");
    let version_index: VersionIndex = fetch_metadata_json(client, &version_url).await?;

    if version_index.versions.is_empty() {
        return Err(NuGetError::NoVersions(id.to_string()));
    }

    let version = select_version(id, pkg.version.as_deref(), &version_index.versions)?;
    if pkg.version.as_deref() != Some(version.as_str()) {
        // The feed lists the platform as `29.0.60382`, its manifest says
        // `29.0.60382.0`.
        let same_build = pkg.version.as_deref().map(parse_version) == Some(parse_version(&version));
        if exact && !same_build {
            return Err(NuGetError::VersionNotFound {
                id: id.to_string(),
                version: pkg.version.clone().unwrap_or_default(),
            });
        }
        info!(
            requested = ?pkg.version,
            resolved = %version,
            "Resolved NuGet package version"
        );
    }

    let nupkg_url = format!(
        "{}{}/{}/{}.{}.nupkg",
        base_url, id_lower, version, id_lower, version
    );
    info!(
        package = %pkg.display_name,
        version = %version,
        "Downloading package"
    );
    let mut response = get_with_retry(client, &nupkg_url).await?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_NUPKG_BYTES)
    {
        return Err(body_too_large_error(
            &pkg.display_name,
            response.content_length().unwrap_or_default(),
            MAX_NUPKG_BYTES,
        ));
    }

    tokio::fs::create_dir_all(dest).await?;
    let nupkg_tmp = download_temp_path(dest, id);
    let (_partial, mut file) = crate::retry::PartialFile::create(&nupkg_tmp)?;
    let mut received = 0u64;
    while let Some(chunk) = response.chunk().await? {
        received = received
            .checked_add(chunk.len() as u64)
            .ok_or_else(|| body_too_large_error(&pkg.display_name, u64::MAX, MAX_NUPKG_BYTES))?;
        if received > MAX_NUPKG_BYTES {
            return Err(body_too_large_error(
                &pkg.display_name,
                received,
                MAX_NUPKG_BYTES,
            ));
        }
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    crate::retry::check_deadline()?;
    let app_result = extract_app_from_nupkg_file(
        &nupkg_tmp,
        dest,
        &pkg.display_name,
        &pkg.app_id,
        pkg.version.as_deref().unwrap_or(&version),
    );
    let app_path = app_result?;
    info!(
        package = %pkg.display_name,
        path = %app_path.display(),
        "Extracted .app file"
    );

    Ok(app_path)
}

fn select_version(
    package_id: &str,
    requested: Option<&str>,
    versions: &[String],
) -> Result<String, NuGetError> {
    if versions.is_empty() {
        return Err(NuGetError::NoVersions(package_id.to_string()));
    }
    if let Some(requested) = requested {
        if let Some(exact) = versions
            .iter()
            .find(|version| version.as_str() == requested)
        {
            return Ok(exact.clone());
        }
        let prefix = version_prefix(requested);
        let minimum = parse_version(requested);
        // Dependency versions are minimums in AL: staying inside the requested
        // major.minor line is not enough — a candidate below the requested
        // build/revision would fail the post-download dependency check, so
        // report "not found" instead of resolving it.
        return versions
            .iter()
            .filter(|version| version.starts_with(&prefix) && parse_version(version) >= minimum)
            .max_by_key(|version| parse_version(version))
            .cloned()
            .ok_or_else(|| NuGetError::VersionNotFound {
                id: package_id.to_string(),
                version: requested.to_string(),
            });
    }
    versions
        .iter()
        .max_by_key(|version| parse_version(version))
        .cloned()
        .ok_or_else(|| NuGetError::NoVersions(package_id.to_string()))
}

/// Extract the major.minor prefix from a version string.
///
/// "26.5.0.0" → "26.5."
/// "26.0.40469" → "26.0."
fn version_prefix(version: &str) -> String {
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() >= 2 {
        format!("{}.", parts[..2].join("."))
    } else {
        format!("{}.", version)
    }
}

/// Parse a version string into a tuple of integer components for correct numeric comparison.
///
/// "2.0.999.0"   → (2, 0, 999, 0)
/// "2.0.12345.0" → (2, 0, 12345, 0)
///
/// Components that fail to parse as `u64` are treated as 0 so that malformed
/// versions sort consistently rather than panicking.
fn parse_version(version: &str) -> (u64, u64, u64, u64) {
    let mut parts = version.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    let patch = parts.next().unwrap_or(0);
    let rev = parts.next().unwrap_or(0);
    (major, minor, patch, rev)
}

/// Fetch a JSON metadata response from `url`, refusing bodies larger than
/// `MAX_METADATA_BYTES`. Chunked responses are accepted and counted while
/// streaming; a missing or dishonest `Content-Length` cannot bypass the cap.
async fn fetch_metadata_json<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
) -> Result<T, NuGetError> {
    let mut response = get_with_retry(client, url).await?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_METADATA_BYTES)
    {
        return Err(NuGetError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "Metadata response from {} Content-Length exceeds \
                 {MAX_METADATA_BYTES} byte limit",
                shown(url)
            ),
        )));
    }
    let mut bytes = Vec::with_capacity(
        response
            .content_length()
            .unwrap_or_default()
            .min(MAX_METADATA_BYTES) as usize,
    );
    while let Some(chunk) = response.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) > MAX_METADATA_BYTES as usize {
            return Err(NuGetError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "Metadata response from {} exceeds {MAX_METADATA_BYTES} byte limit",
                    shown(url)
                ),
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

async fn get_with_retry(
    client: &reqwest::Client,
    url: &str,
) -> Result<reqwest::Response, reqwest::Error> {
    for attempt in 1..=MAX_DOWNLOAD_ATTEMPTS {
        match client.get(url).send().await {
            Ok(response)
                if crate::retry::is_retryable_status(response.status().as_u16())
                    && attempt < MAX_DOWNLOAD_ATTEMPTS =>
            {
                let delay = crate::retry::retry_delay(response.headers(), attempt as u32 - 1);
                warn!(url = %shown(url), status = %response.status(), attempt, ?delay, "Transient NuGet response; retrying");
                drop(response);
                tokio::time::sleep(delay).await;
            }
            Ok(response) => {
                return response
                    .error_for_status()
                    .map_err(al_bc::launch::reqwest_error_for_log)
            }
            Err(error) if attempt < MAX_DOWNLOAD_ATTEMPTS => {
                let delay = std::time::Duration::from_millis(200 * (1 << (attempt - 1)));
                let error = al_bc::launch::reqwest_error_for_log(error);
                warn!(url = %shown(url), %error, attempt, ?delay, "Transient NuGet request failure; retrying");
                tokio::time::sleep(delay).await;
            }
            Err(error) => return Err(al_bc::launch::reqwest_error_for_log(error)),
        }
    }
    unreachable!("retry loop always returns on its final attempt")
}

fn body_too_large_error(name: &str, actual: u64, limit: u64) -> NuGetError {
    NuGetError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("Package '{name}' body {actual} exceeds {limit} byte limit"),
    ))
}

fn download_temp_path(dest: &Path, package_id: &str) -> PathBuf {
    let safe_id: String = package_id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    dest.join(format!(
        ".{safe_id}.{}.nupkg.tmp",
        crate::temp_path::unique_token()
    ))
}

async fn get_package_base_address(
    client: &reqwest::Client,
    index_url: &str,
) -> Result<String, NuGetError> {
    debug!(url = %shown(index_url), "Fetching NuGet service index");
    let index: ServiceIndex = fetch_metadata_json(client, index_url).await?;

    let base = index
        .resources
        .iter()
        .find(|r| r.resource_type.starts_with("PackageBaseAddress"))
        .ok_or(NuGetError::NoBaseAddress)?;

    let mut url = base.id.clone();
    if !url.ends_with('/') {
        url.push('/');
    }

    // Package downloads over plain HTTP from another host can be substituted
    // in transit and there is no checksum to verify. The base address accepts
    // what the feed URL check accepts (https, or http on loopback), and
    // `AL_LSP_ALLOW_HTTP_FEED=1` opts in to any other http address.
    if !is_acceptable_feed_url(&url) {
        let allow_http = std::env::var("AL_LSP_ALLOW_HTTP_FEED")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        if !base_address_allowed(&url, allow_http) {
            return Err(NuGetError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "PackageBaseAddress {} is not HTTPS or a loopback address. \
                     Refusing to download over plain HTTP. Set \
                     AL_LSP_ALLOW_HTTP_FEED=1 to allow it.",
                    shown(&url)
                ),
            )));
        }
        warn!(
            url = %shown(&url),
            "PackageBaseAddress is HTTP — explicitly allowed via AL_LSP_ALLOW_HTTP_FEED"
        );
    }

    Ok(url)
}

/// Whether a PackageBaseAddress may be downloaded from: anything
/// [`is_acceptable_feed_url`] accepts, or any http address when
/// `AL_LSP_ALLOW_HTTP_FEED` is set.
fn base_address_allowed(url: &str, allow_http: bool) -> bool {
    is_acceptable_feed_url(url) || (allow_http && url.starts_with("http://"))
}

#[cfg(test)]
fn extract_app_from_nupkg(
    nupkg_bytes: &[u8],
    dest: &Path,
    display_name: &str,
) -> Result<PathBuf, NuGetError> {
    let cursor = std::io::Cursor::new(nupkg_bytes);
    extract_app_from_nupkg_reader(cursor, dest, display_name, None)
}

fn extract_app_from_nupkg_file(
    nupkg_path: &Path,
    dest: &Path,
    display_name: &str,
    expected_app_id: &str,
    expected_version: &str,
) -> Result<PathBuf, NuGetError> {
    extract_app_from_nupkg_reader(
        std::fs::File::open(nupkg_path)?,
        dest,
        display_name,
        Some((expected_app_id, expected_version)),
    )
}

fn extract_app_from_nupkg_reader<R: std::io::Read + std::io::Seek>(
    reader: R,
    dest: &Path,
    display_name: &str,
    expected: Option<(&str, &str)>,
) -> Result<PathBuf, NuGetError> {
    let mut reader = reader;
    crate::app_reader::check_archive_directory(&mut reader)?;
    let mut archive = zip::ZipArchive::new(reader)?;
    const MAX_ARCHIVE_ENTRIES: usize = 200_000;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        return Err(NuGetError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "nupkg contains {} entries; limit is {MAX_ARCHIVE_ENTRIES}",
                archive.len()
            ),
        )));
    }

    for i in 0..archive.len() {
        let file = archive.by_index(i)?;
        let name = file.name()?.to_string();

        if name.to_lowercase().ends_with(".app") {
            // Take the bare filename, then resolve it with the same joiner the
            // package inspector uses, which drops root and drive prefixes and
            // rejects traversal. String checks alone let `C:evil.app` through,
            // and on Windows `PathBuf::push` would then write it to the current
            // directory of drive C instead of under `dest`.
            let bare = name.rsplit(['/', '\\']).next().unwrap_or(&name);
            let out_path = super::app_inspect::safe_join(dest, bare)
                .filter(|path| path.parent() == Some(dest) && path.file_name().is_some());
            let Some(out_path) = out_path else {
                warn!(entry = %name, "Skipping unsafe ZIP entry (potential ZIP-slip)");
                continue;
            };
            let raw_filename = out_path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_string();
            static EXTRACT_SEQUENCE: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let sequence = EXTRACT_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp_path = dest.join(format!(
                ".{raw_filename}.{}.{}.tmp",
                std::process::id(),
                sequence
            ));

            std::fs::create_dir_all(dest)?;
            let mut out_file = std::fs::File::create_new(&tmp_path)?;
            let _partial = crate::retry::PartialFile(&tmp_path);
            {
                // Match the .app reader's 200 MB cap so downloads cannot
                // publish an artifact the symbol engine will immediately reject.
                // Use Read::take explicitly to avoid ambiguity with Iterator::take.
                const MAX_APP_SIZE: u64 = super::app_reader::MAX_APP_FILE_SIZE;
                let mut limited = std::io::Read::take(file, MAX_APP_SIZE + 1);
                let bytes_copied = std::io::copy(&mut limited, &mut out_file)?;
                if bytes_copied > MAX_APP_SIZE {
                    return Err(NuGetError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "Extracted .app file exceeds {:.0} MB limit — possible decompression bomb or oversized package",
                            MAX_APP_SIZE as f64 / 1_048_576.0
                        ),
                    )));
                }
                out_file.flush()?;
                out_file.sync_all()?;
                drop(out_file);
            }
            // Keep the ordinary app of a ready to run package. The compiled
            // server files around it are more than half of its size.
            let inner_path = tmp_path.with_extension("inner.tmp");
            let _inner_partial = crate::retry::PartialFile(&inner_path);
            let app_path = if super::app_reader::unwrap_ready_to_run(&tmp_path, &inner_path)? {
                &inner_path
            } else {
                &tmp_path
            };
            // Reject corrupt/truncated payloads before they become visible in
            // the package folder. Manifest-only validation avoids the much
            // larger SymbolReference parse that normal indexing performs next.
            let manifest = super::app_reader::read_downloaded_manifest(app_path)?;
            if let Some((expected_id, expected_version)) = expected {
                if !manifest.app_id.eq_ignore_ascii_case(expected_id)
                    || !crate::model::version_at_least(&manifest.version, expected_version)
                {
                    return Err(NuGetError::PackageIdentityMismatch {
                        expected_id: expected_id.to_string(),
                        expected_version: expected_version.to_string(),
                        actual_id: manifest.app_id,
                        actual_version: manifest.version,
                    });
                }
            }
            crate::retry::check_deadline()?;
            std::fs::rename(app_path, &out_path)?;
            return Ok(out_path);
        }
    }

    warn!(
        package = %display_name,
        "No safe .app file found in nupkg"
    );
    Err(NuGetError::NoAppInNupkg)
}

fn nuget_manifest_satisfies(path: &Path, package: &PackageRef) -> bool {
    super::app_reader::read_app_manifest_file(path).is_ok_and(|manifest| {
        manifest.app_id.eq_ignore_ascii_case(&package.app_id)
            && package
                .version
                .as_deref()
                .is_none_or(|version| crate::model::version_at_least(&manifest.version, version))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nupkg_counts_central_headers_before_the_parse() {
        let dest = tempfile::tempdir().unwrap();
        let nupkg = crate::app_reader::zip64_archive_with_uncounted_headers();
        let error = extract_app_from_nupkg(&nupkg, dest.path(), "Test")
            .unwrap_err()
            .to_string();
        assert!(error.contains("too many entries"), "{error}");
    }

    #[test]
    fn loopback_http_base_address_is_accepted() {
        assert!(base_address_allowed(
            "http://127.0.0.1:5000/v3/flatcontainer/",
            false
        ));
        assert!(base_address_allowed(
            "http://localhost:5000/v3/flatcontainer/",
            false
        ));
        assert!(base_address_allowed(
            "http://[::1]:5000/v3/flatcontainer/",
            false
        ));
        assert!(base_address_allowed(
            "https://feed.example.com/flat/",
            false
        ));
        assert!(!base_address_allowed("http://10.0.0.5/flat/", false));
        assert!(base_address_allowed("http://10.0.0.5/flat/", true));
        assert!(!base_address_allowed("ftp://127.0.0.1/flat/", true));
    }

    #[test]
    fn a_feed_url_must_be_https_or_loopback_http() {
        assert!(is_acceptable_feed_url(
            "https://dynamicssmb2.pkgs.visualstudio.com/x/v3/index.json"
        ));
        assert!(is_acceptable_feed_url(
            "http://localhost:8081/v3/index.json"
        ));
        assert!(is_acceptable_feed_url(
            "http://127.0.0.1:8081/v3/index.json"
        ));
        assert!(is_acceptable_feed_url("http://[::1]:8081/v3/index.json"));

        // The finding's case: a repository pointing the machine at a host on
        // the developer's network.
        assert!(!is_acceptable_feed_url(
            "http://10.0.0.5:8081/v3/index.json"
        ));
        assert!(!is_acceptable_feed_url(
            "http://nuget.corp.example/index.json"
        ));
        assert!(!is_acceptable_feed_url("file:///etc/passwd"));
        assert!(!is_acceptable_feed_url("gopher://example.com"));
        assert!(!is_acceptable_feed_url(""));
    }

    #[test]
    fn a_client_whose_every_feed_is_refused_does_not_build() {
        let built = NuGetClient::new(vec![NuGetFeed {
            index_url: "http://10.0.0.5:8081/v3/index.json".to_string(),
            microsoft_source: false,
        }]);
        match built {
            Err(NuGetError::NoAcceptableFeed(refused)) => {
                assert!(refused.contains("10.0.0.5"), "{refused}")
            }
            Err(other) => panic!("expected NoAcceptableFeed, got {other}"),
            Ok(_) => panic!("a cleartext feed on the local network must not build a client"),
        }
    }

    fn valid_app_bytes() -> Vec<u8> {
        app_bytes("test-id", "1.0.0.0")
    }

    fn app_bytes(app_id: &str, version: &str) -> Vec<u8> {
        let mut app = Vec::new();
        app.extend_from_slice(b"NAVX");
        app.extend_from_slice(&1u32.to_le_bytes());
        app.extend_from_slice(&[0u8; 32]);
        let mut zip_bytes = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut zip_bytes));
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("NavxManifest.xml", options)
                .expect("manifest entry");
            write!(
                zip,
                r#"<Package><App Id="{app_id}" Name="Test" Publisher="Test" Version="{version}" /></Package>"#
            )
            .expect("manifest body");
            zip.start_file("SymbolReference.json", options)
                .expect("symbols entry");
            zip.write_all(br#"{"Tables":[]}"#).expect("symbols body");
            zip.finish().expect("finish app archive");
        }
        app.extend_from_slice(&zip_bytes);
        app
    }

    #[test]
    fn resolve_core_system_application() {
        let deps = vec![AppDependency {
            id: "63ca2fa4-4f03-4f2b-a480-172fef340d3f".to_string(),
            name: "System Application".to_string(),
            publisher: "Microsoft".to_string(),
            version: "24.0.12345.0".to_string(),
        }];

        let refs = resolve_dependencies(&deps, None);
        assert_eq!(refs.len(), 1);
        assert_eq!(
            refs[0].id,
            "Microsoft.SystemApplication.symbols.63ca2fa4-4f03-4f2b-a480-172fef340d3f"
        );
        assert_eq!(refs[0].version.as_deref(), Some("24.0.12345.0"));
    }

    #[test]
    fn microsoft_apps_have_an_id_for_the_source_feeds() {
        let dep = |id: &str, name: &str, publisher: &str| AppDependency {
            id: id.into(),
            name: name.into(),
            publisher: publisher.into(),
            version: "29.0.0.0".into(),
        };
        let deps = [
            dep(APPLICATION_APP_ID, "Application", "Microsoft"),
            dep(BASE_APPLICATION_APP_ID, "Base Application", "Microsoft"),
            dep(
                BUSINESS_FOUNDATION_APP_ID,
                "Business Foundation",
                "Microsoft",
            ),
            dep(SYSTEM_APPLICATION_APP_ID, "System Application", "Microsoft"),
            dep(SYSTEM_APP_ID, "System", "Microsoft"),
            dep("AAAA", "Email - Outlook REST API", "Microsoft"),
            dep("BBBB", "Partner App", "Partner"),
        ];
        let ids = |country| -> Vec<Option<String>> {
            resolve_dependencies(&deps, country)
                .into_iter()
                .map(|package| package.source_id)
                .collect()
        };
        assert_eq!(
            ids(None),
            [
                Some("Microsoft.Application".to_string()),
                Some(format!(
                    "Microsoft.BaseApplication.{BASE_APPLICATION_APP_ID}"
                )),
                Some(format!(
                    "Microsoft.BusinessFoundation.{BUSINESS_FOUNDATION_APP_ID}"
                )),
                Some(format!(
                    "Microsoft.SystemApplication.{SYSTEM_APPLICATION_APP_ID}"
                )),
                Some("Microsoft.Platform".to_string()),
                Some("Microsoft.Email-OutlookRESTAPI.aaaa".to_string()),
                None,
            ]
        );
        let german = ids(Some("de"));
        assert_eq!(german[0].as_deref(), Some("Microsoft.Application.DE"));
        assert_eq!(
            german[1],
            Some(format!(
                "Microsoft.BaseApplication.DE.{BASE_APPLICATION_APP_ID}"
            ))
        );
    }

    fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut bytes));
        for (name, body) in entries {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(body).unwrap();
        }
        zip.finish().unwrap();
        bytes
    }

    /// Microsoft's outer package around `inner`, with the NAVX header it has.
    fn ready_to_run(inner_name: &str, inner: &[u8]) -> Vec<u8> {
        let manifest = br#"{"EmbeddedAppName":"Test","EmbeddedAppFileName":"inner.app"}"#;
        let mut app = b"NAVX".to_vec();
        app.extend_from_slice(&[0u8; 36]);
        app.extend(zip_of(&[
            ("readytorunappmanifest.json", manifest),
            (inner_name, inner),
            ("publishedartifacts/server.dll", b"compiled"),
        ]));
        app
    }

    #[test]
    fn a_ready_to_run_package_is_saved_as_its_ordinary_app() {
        let dest = tempfile::tempdir().unwrap();
        let inner = valid_app_bytes();
        let nupkg = zip_of(&[(
            "Microsoft_Test_1.0.0.0.app",
            &ready_to_run("inner.app", &inner),
        )]);
        let path = extract_app_from_nupkg(&nupkg, dest.path(), "Test").unwrap();
        assert_eq!(path.file_name().unwrap(), "Microsoft_Test_1.0.0.0.app");
        assert_eq!(std::fs::read(&path).unwrap(), inner);
        let left: Vec<_> = std::fs::read_dir(dest.path()).unwrap().collect();
        assert_eq!(left.len(), 1, "{left:?}");
    }

    #[test]
    fn a_ready_to_run_package_without_its_app_leaves_nothing_behind() {
        let dest = tempfile::tempdir().unwrap();
        let nupkg = zip_of(&[("Test.app", &ready_to_run("other.app", &valid_app_bytes()))]);
        extract_app_from_nupkg(&nupkg, dest.path(), "Test").unwrap_err();
        assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 0);
    }

    /// Serve one feed at `/{name}/` that holds `id` 1.0.0.0 with `app` inside.
    async fn mount_feed(server: &wiremock::MockServer, name: &str, id: &str, app: &[u8]) {
        mount_feed_version(server, name, id, app, "1.0.0.0").await;
    }

    async fn mount_feed_version(
        server: &wiremock::MockServer,
        name: &str,
        id: &str,
        app: &[u8],
        version: &str,
    ) {
        use wiremock::{matchers::path, Mock, ResponseTemplate};
        let nupkg = zip_of(&[("Microsoft_Test_1.0.0.0.app", app)]);
        let index = format!(
            r#"{{"resources":[{{"@id":"{}/{name}/flat/","@type":"PackageBaseAddress/3.0.0"}}]}}"#,
            server.uri()
        );
        let answers = [
            (format!("/{name}/index.json"), index.into_bytes()),
            (
                format!("/{name}/flat/{id}/index.json"),
                format!(r#"{{"versions":["{version}"]}}"#).into_bytes(),
            ),
            (
                format!("/{name}/flat/{id}/{version}/{id}.{version}.nupkg"),
                nupkg,
            ),
        ];
        for (at, body) in answers {
            Mock::given(path(at))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
                .mount(server)
                .await;
        }
    }

    async fn requested_paths(server: &wiremock::MockServer) -> Vec<String> {
        let requests = server.received_requests().await.unwrap();
        requests.iter().map(|r| r.url.path().to_string()).collect()
    }

    fn source_and_symbols_feeds(server: &wiremock::MockServer) -> NuGetClient {
        let feed = |name: &str, microsoft_source| NuGetFeed {
            index_url: format!("{}/{name}/index.json", server.uri()),
            microsoft_source,
        };
        NuGetClient::new(vec![feed("source", true), feed("symbols", false)]).unwrap()
    }

    #[tokio::test]
    async fn a_microsoft_app_comes_from_the_source_feed() {
        let server = wiremock::MockServer::start().await;
        let inner = app_bytes("aaaa", "1.0.0.0");
        let app = ready_to_run("inner.app", &inner);
        mount_feed(&server, "source", "microsoft.test.aaaa", &app).await;
        let dest = tempfile::tempdir().unwrap();
        let dep = AppDependency {
            id: "aaaa".into(),
            name: "Test".into(),
            publisher: "Microsoft".into(),
            version: "1.0.0.0".into(),
        };
        let client = source_and_symbols_feeds(&server);
        let result = client.download_all(&[dep], dest.path()).await.remove(0);
        assert_eq!(std::fs::read(result.unwrap()).unwrap(), inner);
        let paths = requested_paths(&server).await;
        assert!(paths.iter().all(|p| p.starts_with("/source/")), "{paths:?}");
    }

    #[tokio::test]
    async fn an_unusable_source_package_falls_back_to_the_symbols_feed() {
        let server = wiremock::MockServer::start().await;
        let wrapped = ready_to_run("other.app", &app_bytes("aaaa", "1.0.0.0"));
        let symbols = app_bytes("aaaa", "1.0.0.0");
        mount_feed(&server, "source", "microsoft.test.aaaa", &wrapped).await;
        mount_feed(&server, "symbols", "microsoft.test.symbols.aaaa", &symbols).await;
        let dest = tempfile::tempdir().unwrap();
        let dep = AppDependency {
            id: "aaaa".into(),
            name: "Test".into(),
            publisher: "Microsoft".into(),
            version: "1.0.0.0".into(),
        };
        let client = source_and_symbols_feeds(&server);
        let result = client.download_all(&[dep], dest.path()).await.remove(0);
        assert_eq!(std::fs::read(result.unwrap()).unwrap(), symbols);
    }

    #[tokio::test]
    async fn another_publishers_app_is_not_asked_for_on_a_source_feed() {
        let server = wiremock::MockServer::start().await;
        let app = app_bytes("bbbb", "1.0.0.0");
        mount_feed(&server, "symbols", "partner.test.symbols.bbbb", &app).await;
        let dest = tempfile::tempdir().unwrap();
        let dep = AppDependency {
            id: "bbbb".into(),
            name: "Test".into(),
            publisher: "Partner".into(),
            version: "1.0.0.0".into(),
        };
        let client = source_and_symbols_feeds(&server);
        let result = client.download_all(&[dep], dest.path()).await.remove(0);
        assert_eq!(std::fs::read(result.unwrap()).unwrap(), app);
        let paths = requested_paths(&server).await;
        assert!(
            paths.iter().all(|p| p.starts_with("/symbols/")),
            "{paths:?}"
        );
    }

    /// An app with `declarations`, and with an AL file when `source` is set.
    fn microsoft_app(declarations: &str, source: bool) -> Vec<u8> {
        let manifest = br#"<Package><App Id="aaaa" Name="Test" Publisher="Microsoft" Version="1.0.0.0"/></Package>"#;
        let mut entries: Vec<(&str, &[u8])> = vec![
            ("NavxManifest.xml", manifest),
            ("SymbolReference.json", declarations.as_bytes()),
        ];
        if source {
            entries.push(("src/Test.al", b"codeunit 1 Test { }"));
        }
        let mut app = b"NAVX".to_vec();
        app.extend_from_slice(&[0u8; 36]);
        app.extend(zip_of(&entries));
        app
    }

    /// Run the upgrade over one present package against one source feed.
    /// Returns the outcome, the file afterwards and the names left in the folder.
    async fn upgrade(
        present: &[u8],
        on_feed: &[u8],
        version: &str,
    ) -> (Vec<Result<(), String>>, Vec<u8>, usize) {
        let server = wiremock::MockServer::start().await;
        mount_feed_version(&server, "source", "microsoft.test.aaaa", on_feed, version).await;
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("Microsoft_Test_1.0.0.0.app");
        std::fs::write(&path, present).unwrap();
        let client = source_and_symbols_feeds(&server);
        let done = client
            .add_source(std::slice::from_ref(&path), folder.path())
            .await;
        (
            done.into_iter().map(|upgrade| upgrade.result).collect(),
            std::fs::read(&path).unwrap(),
            std::fs::read_dir(folder.path()).unwrap().count(),
        )
    }

    #[tokio::test]
    async fn a_present_package_gets_the_source_of_its_own_build() {
        let with_source = microsoft_app("{}", true);
        let (done, file, left) =
            upgrade(&microsoft_app("{}", false), &with_source, "1.0.0.0").await;
        assert_eq!(done, [Ok(())]);
        assert_eq!(file, with_source);
        assert_eq!(left, 1);
    }

    #[tokio::test]
    async fn a_present_package_only_takes_its_own_build() {
        let present = microsoft_app("{}", false);
        let with_source = microsoft_app("{}", true);
        let (done, _, _) = upgrade(&present, &with_source, "1.0.0").await;
        assert_eq!(done, [Ok(())], "1.0.0 and 1.0.0.0 are one build");
        let (done, file, _) = upgrade(&present, &with_source, "1.0.1.0").await;
        assert!(done[0].is_err(), "{done:?}");
        assert_eq!(file, present);
    }

    #[tokio::test]
    async fn a_present_package_stays_when_the_declarations_differ() {
        let present = microsoft_app("{}", false);
        let other_country = microsoft_app(r#"{"Tables":[]}"#, true);
        let (done, file, left) = upgrade(&present, &other_country, "1.0.0.0").await;
        assert!(done[0].is_err(), "{done:?}");
        assert_eq!(file, present);
        assert_eq!(left, 1);
    }

    #[tokio::test]
    async fn a_present_package_with_source_is_not_downloaded_again() {
        let present = microsoft_app("{}", true);
        let (done, file, _) = upgrade(&present, &microsoft_app("{}", true), "1.0.0.0").await;
        assert!(done.is_empty(), "{done:?}");
        assert_eq!(file, present);
    }

    /// (`al.symbolsCountryRegion` parity): localized core apps
    /// resolve to country-specific packages; platform packages and the "w1"
    /// worldwide marker stay unsuffixed.
    #[test]
    fn resolve_dependencies_applies_country_region_to_localized_apps() {
        let deps = vec![
            AppDependency {
                id: "c1335042-3002-4257-bf8a-75c898ccb1b8".to_string(),
                name: "Application".to_string(),
                publisher: "Microsoft".to_string(),
                version: "26.5.0.0".to_string(),
            },
            AppDependency {
                id: "437dbf0e-84ff-417a-965d-ed2bb9650972".to_string(),
                name: "Base Application".to_string(),
                publisher: "Microsoft".to_string(),
                version: "26.5.0.0".to_string(),
            },
            AppDependency {
                id: "8874ed3a-0643-4247-9ced-7a7002f7135d".to_string(),
                name: "System".to_string(),
                publisher: "Microsoft".to_string(),
                version: "26.0.0.0".to_string(),
            },
        ];
        let refs = resolve_dependencies(&deps, Some("de"));
        assert_eq!(refs[0].id, "Microsoft.Application.DE.symbols");
        assert_eq!(
            refs[1].id,
            "Microsoft.BaseApplication.DE.symbols.437dbf0e-84ff-417a-965d-ed2bb9650972"
        );
        // Platform is country-invariant.
        assert_eq!(refs[2].id, "Microsoft.Platform.symbols");

        // "w1" (and case variants) means worldwide — identical to None.
        let w1 = resolve_dependencies(&deps, Some("W1"));
        assert_eq!(w1[0].id, "Microsoft.Application.symbols");
        let none = resolve_dependencies(&deps, None);
        assert_eq!(none[0].id, "Microsoft.Application.symbols");
    }

    #[test]
    fn resolve_core_application() {
        let deps = vec![AppDependency {
            id: "c1335042-3002-4257-bf8a-75c898ccb1b8".to_string(),
            name: "Application".to_string(),
            publisher: "Microsoft".to_string(),
            version: "26.5.0.0".to_string(),
        }];

        let refs = resolve_dependencies(&deps, None);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].id, "Microsoft.Application.symbols");
    }

    #[test]
    fn resolve_core_platform() {
        let deps = vec![AppDependency {
            id: "8874ed3a-0643-4247-9ced-7a7002f7135d".to_string(),
            name: "System".to_string(),
            publisher: "Microsoft".to_string(),
            version: "1.0.0.0".to_string(),
        }];

        let refs = resolve_dependencies(&deps, None);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].id, "Microsoft.Platform.symbols");
    }

    #[test]
    fn resolve_core_base_application() {
        let deps = vec![AppDependency {
            id: "437dbf0e-84ff-417a-965d-ed2bb9650972".to_string(),
            name: "Base Application".to_string(),
            publisher: "Microsoft".to_string(),
            version: "26.0.0.0".to_string(),
        }];

        let refs = resolve_dependencies(&deps, None);
        assert_eq!(refs.len(), 1);
        assert_eq!(
            refs[0].id,
            "Microsoft.BaseApplication.symbols.437dbf0e-84ff-417a-965d-ed2bb9650972"
        );
    }

    #[test]
    fn resolve_core_business_foundation() {
        let deps = vec![AppDependency {
            id: "f3552374-a1f2-4356-848e-196002525837".to_string(),
            name: "Business Foundation".to_string(),
            publisher: "Microsoft".to_string(),
            version: "26.0.0.0".to_string(),
        }];

        let refs = resolve_dependencies(&deps, None);
        assert_eq!(refs.len(), 1);
        assert_eq!(
            refs[0].id,
            "Microsoft.BusinessFoundation.symbols.f3552374-a1f2-4356-848e-196002525837"
        );
    }

    #[test]
    fn resolve_core_id_is_case_insensitive() {
        // The match arms lowercase the id first, so an UPPERCASE GUID from
        // app.json must still hit the special-naming branch (no general fallback).
        let deps = vec![AppDependency {
            id: "C1335042-3002-4257-BF8A-75C898CCB1B8".to_string(),
            name: "Application".to_string(),
            publisher: "Microsoft".to_string(),
            version: "26.5.0.0".to_string(),
        }];

        let refs = resolve_dependencies(&deps, None);
        assert_eq!(refs[0].id, "Microsoft.Application.symbols");
    }

    #[test]
    fn resolve_third_party_lowercases_guid_and_strips_spaces() {
        let deps = vec![AppDependency {
            id: "AB12CD34-0000-0000-0000-000000000000".to_string(),
            name: "Cool Tool".to_string(),
            publisher: "Acme Corp".to_string(),
            version: "1.0.0.0".to_string(),
        }];

        let refs = resolve_dependencies(&deps, None);
        assert_eq!(
            refs[0].id,
            "AcmeCorp.CoolTool.symbols.ab12cd34-0000-0000-0000-000000000000"
        );
        assert_eq!(refs[0].display_name, "Cool Tool");
    }

    #[test]
    fn resolve_dependencies_preserves_order_and_count() {
        let deps = vec![
            AppDependency {
                id: "id-a".to_string(),
                name: "A".to_string(),
                publisher: "P".to_string(),
                version: "1.0.0.0".to_string(),
            },
            AppDependency {
                id: "id-b".to_string(),
                name: "B".to_string(),
                publisher: "P".to_string(),
                version: "2.0.0.0".to_string(),
            },
        ];
        let refs = resolve_dependencies(&deps, None);
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].display_name, "A");
        assert_eq!(refs[1].display_name, "B");
        assert_eq!(refs[0].version.as_deref(), Some("1.0.0.0"));
        assert_eq!(refs[1].version.as_deref(), Some("2.0.0.0"));
    }

    #[test]
    fn nuget_feed_default_points_at_public_feed() {
        let feed = NuGetFeed::default();
        assert_eq!(feed.index_url, "https://api.nuget.org/v3/index.json");
    }

    #[test]
    fn version_prefix_extracts_major_minor() {
        assert_eq!(version_prefix("26.5.0.0"), "26.5.");
        assert_eq!(version_prefix("26.0.40469"), "26.0.");
        assert_eq!(version_prefix("12.3"), "12.3.");
    }

    #[test]
    fn version_prefix_single_component_falls_back() {
        // Fewer than two components: the whole string plus a trailing dot.
        assert_eq!(version_prefix("26"), "26.");
        assert_eq!(version_prefix(""), ".");
    }

    #[test]
    fn version_selection_is_numeric_and_does_not_depend_on_feed_order() {
        let versions = vec![
            "26.5.999.0".to_string(),
            "25.9.99999.0".to_string(),
            "26.5.12345.0".to_string(),
            "26.4.99999.0".to_string(),
        ];
        assert_eq!(
            select_version("pkg", Some("26.5.0.0"), &versions).unwrap(),
            "26.5.12345.0"
        );
        assert_eq!(
            select_version("pkg", None, &versions).unwrap(),
            "26.5.12345.0"
        );
    }

    #[test]
    fn version_selection_never_silently_crosses_requested_release_line() {
        let versions = vec!["25.5.0.0".to_string(), "27.0.0.0".to_string()];
        assert!(matches!(
            select_version("pkg", Some("26.5.0.0"), &versions),
            Err(NuGetError::VersionNotFound { .. })
        ));
    }

    /// Dependency versions are minimums: a feed that only offers versions
    /// *below* the requested minimum in the same major.minor line must report
    /// "not found" instead of resolving a package that cannot satisfy the
    /// dependency.
    #[test]
    fn version_selection_rejects_candidates_below_requested_minimum() {
        let versions = vec!["26.5.50.0".to_string(), "26.5.99.0".to_string()];
        assert!(matches!(
            select_version("pkg", Some("26.5.100.0"), &versions),
            Err(NuGetError::VersionNotFound { .. })
        ));

        // A candidate at or above the minimum still resolves.
        let versions = vec!["26.5.50.0".to_string(), "26.5.100.0".to_string()];
        assert_eq!(
            select_version("pkg", Some("26.5.100.0"), &versions).unwrap(),
            "26.5.100.0"
        );
        let versions = vec!["26.5.150.0".to_string()];
        assert_eq!(
            select_version("pkg", Some("26.5.100.0"), &versions).unwrap(),
            "26.5.150.0"
        );
    }

    #[test]
    fn resolve_third_party_dependency() {
        let deps = vec![AppDependency {
            id: "id-2".to_string(),
            name: "My App".to_string(),
            publisher: "Contoso Ltd".to_string(),
            version: "1.0.0.0".to_string(),
        }];

        let refs = resolve_dependencies(&deps, None);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].id, "ContosoLtd.MyApp.symbols.id-2");
    }

    #[test]
    fn extract_app_from_nupkg_test() {
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let mut nupkg_buf = Vec::new();
        {
            let cursor = std::io::Cursor::new(&mut nupkg_buf);
            let mut zip = zip::ZipWriter::new(cursor);
            let options = SimpleFileOptions::default();

            zip.start_file("[Content_Types].xml", options).unwrap();
            zip.write_all(b"<xml/>").unwrap();

            zip.start_file("Microsoft.Application.symbols.app", options)
                .unwrap();
            zip.write_all(&valid_app_bytes()).unwrap();

            zip.finish().unwrap();
        }

        let dest = std::env::temp_dir().join("al-symbols-test-nupkg");
        let _ = std::fs::create_dir_all(&dest);

        let result = extract_app_from_nupkg(&nupkg_buf, &dest, "Test");
        assert!(result.is_ok());
        let path = result.unwrap();
        assert!(path.to_str().unwrap().ends_with(".app"));

        let _ = std::fs::remove_dir_all(&dest);
    }

    #[test]
    fn extract_app_strips_subfolder_path() {
        // A .app nested in a subfolder must be extracted to dest using only the
        // bare filename — the path prefix is stripped (ZIP-slip defence).
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let mut nupkg_buf = Vec::new();
        {
            let cursor = std::io::Cursor::new(&mut nupkg_buf);
            let mut zip = zip::ZipWriter::new(cursor);
            let options = SimpleFileOptions::default();
            zip.start_file("lib/net/Nested.app", options).unwrap();
            zip.write_all(&valid_app_bytes()).unwrap();
            zip.finish().unwrap();
        }

        let dest = std::env::temp_dir().join("al-symbols-test-subfolder");
        let _ = std::fs::remove_dir_all(&dest);
        let result = extract_app_from_nupkg(&nupkg_buf, &dest, "Test");
        let path = result.expect("nested .app should extract");
        assert_eq!(path, dest.join("Nested.app"));
        assert!(dest.join("Nested.app").exists());
        assert!(!dest.join("lib").exists(), "subfolder must not be created");
        let _ = std::fs::remove_dir_all(&dest);
    }

    /// Entry names a feed could use to escape `dest`: a Windows drive-relative
    /// name, an absolute path, traversal, and backslash separators. Each has
    /// to land directly in `dest`.
    #[test]
    fn extract_app_contains_hostile_entry_names() {
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        for (entry, expected) in [
            ("C:evil.app", Some("evil.app")),
            ("/etc/cron.d/evil.app", Some("evil.app")),
            ("..\\..\\evil.app", Some("evil.app")),
            ("lib\\net\\Nested.app", Some("Nested.app")),
            ("../evil.app", Some("evil.app")),
        ] {
            let mut nupkg_buf = Vec::new();
            {
                let cursor = std::io::Cursor::new(&mut nupkg_buf);
                let mut zip = zip::ZipWriter::new(cursor);
                let options = SimpleFileOptions::default();
                zip.start_file(format!("{entry}.app"), options).unwrap();
                zip.write_all(&valid_app_bytes()).unwrap();
                zip.finish().unwrap();
            }

            let dest = std::env::temp_dir().join(format!(
                "al-symbols-hostile-{}",
                entry.replace(['/', '\\', ':', '.'], "_")
            ));
            let _ = std::fs::remove_dir_all(&dest);
            let result = extract_app_from_nupkg(&nupkg_buf, &dest, "Test");

            match expected {
                Some(filename) => {
                    let path = result.unwrap_or_else(|error| {
                        panic!("entry {entry:?} should extract safely: {error}")
                    });
                    assert_eq!(
                        path.parent(),
                        Some(dest.as_path()),
                        "entry {entry:?} escaped the destination"
                    );
                    // A drive prefix is only a prefix on Windows; elsewhere
                    // `C:evil.app` is an ordinary file name.
                    let landed = path.file_name().unwrap().to_str().unwrap();
                    assert!(
                        landed == format!("{filename}.app") || !landed.contains(['/', '\\']),
                        "entry {entry:?} landed as {landed}"
                    );
                }
                None => assert!(
                    result.is_err(),
                    "entry {entry:?} must be skipped, got {result:?}"
                ),
            }
            assert!(
                !std::path::Path::new("/tmp/evil.app").exists(),
                "entry {entry:?} wrote outside the destination"
            );
            let _ = std::fs::remove_dir_all(&dest);
        }
    }

    #[test]
    fn a_doubled_dot_inside_a_basename_is_not_traversal() {
        // Traversal is a `..` path *component*. A file name that merely
        // contains two dots is ordinary and extracts under dest.
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let mut nupkg_buf = Vec::new();
        {
            let cursor = std::io::Cursor::new(&mut nupkg_buf);
            let mut zip = zip::ZipWriter::new(cursor);
            let options = SimpleFileOptions::default();
            zip.start_file("lib/evil..payload.app", options).unwrap();
            zip.write_all(&valid_app_bytes()).unwrap();
            zip.finish().unwrap();
        }

        let dest = std::env::temp_dir().join("al-symbols-test-dotdot");
        let _ = std::fs::remove_dir_all(&dest);
        let path = extract_app_from_nupkg(&nupkg_buf, &dest, "Test").expect("extracts");
        assert_eq!(path, dest.join("evil..payload.app"));
        let _ = std::fs::remove_dir_all(&dest);
    }

    #[test]
    fn no_app_in_nupkg() {
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let mut nupkg_buf = Vec::new();
        {
            let cursor = std::io::Cursor::new(&mut nupkg_buf);
            let mut zip = zip::ZipWriter::new(cursor);
            let options = SimpleFileOptions::default();

            zip.start_file("readme.txt", options).unwrap();
            zip.write_all(b"no app here").unwrap();

            zip.finish().unwrap();
        }

        let dest = std::env::temp_dir().join("al-symbols-test-no-app");
        let result = extract_app_from_nupkg(&nupkg_buf, &dest, "Test");
        assert!(matches!(result.unwrap_err(), NuGetError::NoAppInNupkg));
    }

    #[test]
    fn parse_version_numeric_comparison() {
        // "2.0.999.0" must sort BELOW "2.0.12345.0" — lexicographic sort gets this wrong
        assert!(parse_version("2.0.999.0") < parse_version("2.0.12345.0"));
        assert_eq!(parse_version("26.5.0.0"), (26, 5, 0, 0));
        assert_eq!(parse_version("2.0.999.0"), (2, 0, 999, 0));
        assert_eq!(parse_version("2.0.12345.0"), (2, 0, 12345, 0));
        // Malformed components fall back to 0
        assert_eq!(parse_version("1.x.0.0"), (1, 0, 0, 0));
        // Fewer than 4 components are padded with 0
        assert_eq!(parse_version("26.0.40469"), (26, 0, 40469, 0));
    }

    #[test]
    fn parse_version_invalid_empty() {
        assert_eq!(parse_version(""), (0, 0, 0, 0));
    }

    #[test]
    fn extract_app_from_nupkg_atomic_no_tmp_left_on_success() {
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let mut nupkg_buf = Vec::new();
        {
            let cursor = std::io::Cursor::new(&mut nupkg_buf);
            let mut zip = zip::ZipWriter::new(cursor);
            let options = SimpleFileOptions::default();
            zip.start_file("Test.app", options).expect("add zip entry");
            zip.write_all(&valid_app_bytes()).expect("write zip data");
            zip.finish().expect("finalize zip");
        }

        let dest = std::env::temp_dir().join("al-symbols-test-atomic");
        let _ = std::fs::create_dir_all(&dest);

        let result = extract_app_from_nupkg(&nupkg_buf, &dest, "Test");
        assert!(result.is_ok());

        // The .tmp file must not remain after a successful extraction.
        let tmp = dest.join("Test.app.tmp");
        assert!(!tmp.exists(), ".tmp file should have been renamed away");

        let app = dest.join("Test.app");
        assert!(app.exists(), ".app file should exist at final path");

        let _ = std::fs::remove_dir_all(&dest);
    }

    #[derive(Debug, serde::Deserialize)]
    struct DummyJson {
        ok: bool,
    }

    /// Collects everything a `tracing_subscriber::fmt` subscriber writes.
    #[derive(Clone, Default)]
    struct CapturedLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
        type Writer = CapturedLog;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// A feed URL can carry a password or a signed query. Every log level and
    /// every error names the feed by scheme, host and path only.
    #[tokio::test]
    async fn feed_logs_and_errors_hold_no_user_information_or_query() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(503).insert_header("Retry-After", "0"))
            .mount(&server)
            .await;
        let address = server.address().to_string();
        let secret = |scheme: &str, host: &str| {
            let mut url =
                url::Url::parse(&format!("{scheme}://{host}/PATHMARK/v3/index.json")).unwrap();
            url.set_username("feeduser").unwrap();
            url.set_password(Some("PASSMARK")).unwrap();
            url.set_query(Some("sig=QUERYMARK"));
            url.set_fragment(Some("FRAGMARK"));
            url.to_string()
        };

        let log = CapturedLog::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        let client = reqwest::Client::new();
        let mut errors = vec![
            get_package_base_address(&client, &secret("http", &address))
                .await
                .unwrap_err()
                .to_string(),
            // A closed port, for the transport failure retry.
            get_package_base_address(&client, &secret("http", "127.0.0.1:9"))
                .await
                .unwrap_err()
                .to_string(),
        ];
        let refused = NuGetFeed {
            index_url: secret("ftp", "feed.invalid"),
            microsoft_source: false,
        };
        errors.push(NuGetClient::new(vec![refused]).err().unwrap().to_string());
        drop(guard);
        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();

        assert!(text.contains("retrying"), "{text}");
        assert!(text.contains(&address), "the host is kept: {text}");
        for marker in ["PASSMARK", "QUERYMARK", "FRAGMARK", "PATHMARK"] {
            assert!(!text.contains(marker), "{marker} in the log: {text}");
            for error in &errors {
                assert!(!error.contains(marker), "{marker} in an error: {error}");
            }
        }
    }

    /// A feed whose answer does not decode: serde's text quotes the value, so
    /// the log line names the decode error by kind and position only.
    #[tokio::test]
    async fn a_feed_answer_that_does_not_decode_stays_out_of_the_log() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_string(r#"{"version":"3.0.0","resources":"BODYMARK"}"#),
            )
            .mount(&server)
            .await;
        let log = CapturedLog::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        let client = NuGetClient::new(vec![NuGetFeed {
            index_url: format!("{}/v3/index.json", server.uri()),
            microsoft_source: false,
        }])
        .unwrap();
        let dest = tempfile::tempdir().unwrap();
        let package = PackageRef {
            id: "Publisher.App.symbols".into(),
            source_id: None,
            version: Some("1.0.0.0".into()),
            display_name: "App".into(),
            app_id: "00000000-0000-0000-0000-000000000001".into(),
        };
        let error = client.download(&package, dest.path()).await.unwrap_err();
        drop(guard);
        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();

        assert!(text.contains("Feed failed"), "{text}");
        assert!(!text.contains("BODYMARK"), "the answer in the log: {text}");
        let line = error.log_text();
        assert!(line.contains("line 1"), "{line}");
        assert!(!line.contains("BODYMARK"), "{line}");
    }

    #[tokio::test]
    async fn fetch_metadata_json_accepts_small_response() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("Content-Length", "11")
                    .set_body_string(r#"{"ok":true}"#),
            )
            .mount(&server)
            .await;

        let client = reqwest::Client::new();
        let v: DummyJson = fetch_metadata_json(&client, &server.uri()).await.unwrap();
        assert!(v.ok);
    }

    #[tokio::test]
    async fn fetch_metadata_json_accepts_bounded_chunked_response() {
        // Valid chunked feeds are useful and safe: the streaming reader applies
        // the same cap even when no Content-Length is present.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_string(r#"{"ok":true}"#)
                    .insert_header("Transfer-Encoding", "chunked"),
            )
            .mount(&server)
            .await;

        let client = reqwest::Client::new();
        let result: DummyJson = fetch_metadata_json(&client, &server.uri())
            .await
            .expect("bounded chunked response should be accepted");
        assert!(result.ok);
    }

    #[tokio::test]
    async fn fetch_metadata_json_refuses_oversized_content_length() {
        // Negative: a hostile feed claims an enormous Content-Length — we
        // refuse before reading the body.
        let oversize = (MAX_METADATA_BYTES + 1).to_string();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("Content-Length", oversize.as_str())
                    .set_body_string(r#"{"ok":true}"#),
            )
            .mount(&server)
            .await;

        let client = reqwest::Client::new();
        let res: Result<DummyJson, NuGetError> = fetch_metadata_json(&client, &server.uri()).await;
        // Either we caught the lie ourselves (NuGetError::Io with "exceeds")
        // or reqwest noticed the body didn't match the claimed length and
        // returned a transport error. Both outcomes mean: bogus oversize
        // Content-Length does NOT result in successfully deserialised JSON.
        assert!(res.is_err(), "oversized Content-Length must not yield Ok");
    }

    #[test]
    fn lock_for_same_id_returns_same_arc() {
        // Positive: two calls with the same (case-insensitive) id share one
        // mutex, so concurrent downloads will serialise.
        let client = NuGetClient::new(vec![]).expect("NuGet client");
        let a = client
            .lock_for("Microsoft.Foo.symbols.abc-123")
            .expect("package lock");
        let b = client
            .lock_for("microsoft.foo.symbols.abc-123")
            .expect("package lock");
        assert!(
            std::sync::Arc::ptr_eq(&a, &b),
            "case-insensitive same id should yield same mutex"
        );
    }

    #[test]
    fn lock_for_different_ids_returns_different_arcs() {
        // Negative: different package ids must NOT share a mutex, or
        // unrelated downloads would block each other for no reason.
        let client = NuGetClient::new(vec![]).expect("NuGet client");
        let a = client.lock_for("Microsoft.Foo").expect("package lock");
        let b = client.lock_for("Microsoft.Bar").expect("package lock");
        assert!(
            !std::sync::Arc::ptr_eq(&a, &b),
            "different ids must yield independent mutexes"
        );
    }

    #[test]
    fn lock_for_reports_poisoned_package_lock_registry() {
        let client = NuGetClient::new(vec![]).expect("NuGet client");
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = client.package_locks.lock().expect("package lock registry");
            panic!("poison package lock registry for test");
        }));

        let error = client
            .lock_for("Microsoft.Foo")
            .expect_err("poisoned package lock registry must fail");
        assert!(matches!(error, NuGetError::StatePoisoned("package locks")));
    }

    #[tokio::test]
    async fn download_reports_poisoned_completed_download_cache() {
        let client = NuGetClient::new(vec![]).expect("NuGet client");
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = client
                .completed_downloads
                .lock()
                .expect("completed download cache");
            panic!("poison completed download cache for test");
        }));
        let package = PackageRef {
            id: "Microsoft.Foo".into(),
            source_id: None,
            version: Some("1.0.0.0".into()),
            display_name: "Foo".into(),
            app_id: "00000000-0000-0000-0000-000000000000".into(),
        };

        let error = client
            .download(&package, Path::new("/tmp"))
            .await
            .expect_err("poisoned completed-download cache must fail");
        assert!(matches!(
            error,
            NuGetError::StatePoisoned("completed downloads")
        ));
    }

    #[tokio::test]
    async fn a_feed_retry_cannot_restart_the_command_clock() {
        use tokio::time::{Duration, Instant};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(429).insert_header("Retry-After", "10"))
            .mount(&server)
            .await;
        let client = NuGetClient::new(vec![NuGetFeed {
            index_url: server.uri(),
            microsoft_source: false,
        }])
        .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let package = PackageRef {
            id: "Pkg".into(),
            source_id: None,
            display_name: "Pkg".into(),
            version: None,
            app_id: "00000000-0000-0000-0000-000000000000".into(),
        };
        let start = Instant::now();
        let result = crate::within_download_deadline(
            start + Duration::from_millis(150),
            client.download(&package, tmp.path()),
        )
        .await;
        eprintln!("feed retry took {:?}", start.elapsed());
        assert!(start.elapsed() < Duration::from_secs(2));
        let error = match result {
            Err(error) | Ok(Err(NuGetError::Io(error))) => error,
            other => panic!("{other:?}"),
        };
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        assert!(client.lock_for(&package.id).unwrap().try_lock().is_ok());
        assert!(std::fs::read_dir(tmp.path()).unwrap().next().is_none());
    }

    #[tokio::test]
    async fn concurrent_downloads_of_same_package_serialise() {
        // Hammer: spawn 10 tasks that all hold the lock for the same id
        // for 5ms each. If the per-package mutex works, they run strictly
        // sequentially (total >= 50ms) instead of in parallel.
        let client = std::sync::Arc::new(NuGetClient::new(vec![]).expect("NuGet client"));
        let start = std::time::Instant::now();
        let mut handles = Vec::new();
        for _ in 0..10 {
            let c = client.clone();
            handles.push(tokio::spawn(async move {
                let lock = c.lock_for("Pkg.X").expect("package lock");
                let _g = lock.lock().await;
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }));
        }
        for h in handles {
            h.await.expect("task panicked");
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed >= std::time::Duration::from_millis(45),
            "10 × 5ms serial waits should take >= 45ms (got {elapsed:?}) — \
             if they ran concurrently the mutex isn't serialising"
        );
    }

    #[tokio::test]
    async fn completed_download_is_reused_without_another_feed_request() {
        let tmp = tempfile::tempdir().unwrap();
        let artifact = tmp.path().join("Cached.app");
        std::fs::write(&artifact, valid_app_bytes()).unwrap();
        let client = NuGetClient::new(vec![]).expect("NuGet client");
        let package = PackageRef {
            id: "Microsoft.Cached.symbols".into(),
            source_id: None,
            version: Some("1.0.0.0".into()),
            display_name: "Cached".into(),
            app_id: "test-id".into(),
        };
        client.completed_downloads.lock().unwrap().insert(
            (
                tmp.path().to_path_buf(),
                package.id.to_lowercase(),
                package.version.clone(),
            ),
            artifact.clone(),
        );

        let resolved = client
            .download(&package, tmp.path())
            .await
            .expect("completed artifact should be reused even with no feeds");
        assert_eq!(resolved, artifact);
    }

    #[test]
    fn completed_download_requires_matching_identity_and_minimum_version() {
        let tmp = tempfile::tempdir().unwrap();
        let artifact = tmp.path().join("Cached.app");
        std::fs::write(&artifact, app_bytes("expected-id", "2.1.0.0")).unwrap();

        let mut package = PackageRef {
            id: "Microsoft.Cached.symbols".into(),
            source_id: None,
            version: Some("2.0.0.0".into()),
            display_name: "Cached".into(),
            app_id: "EXPECTED-ID".into(),
        };
        assert!(nuget_manifest_satisfies(&artifact, &package));

        package.app_id = "different-id".into();
        assert!(!nuget_manifest_satisfies(&artifact, &package));

        package.app_id = "expected-id".into();
        package.version = Some("2.2.0.0".into());
        assert!(!nuget_manifest_satisfies(&artifact, &package));
    }

    /// Mount a service index that advertises `base_id` as a PackageBaseAddress
    /// resource (alongside an unrelated resource to prove selection works).
    async fn mount_service_index(server: &wiremock::MockServer, base_id: &str) {
        let body = format!(
            r#"{{"resources":[
                {{"@id":"https://example/search","@type":"SearchQueryService"}},
                {{"@id":"{base_id}","@type":"PackageBaseAddress/3.0.0"}}
            ]}}"#
        );
        let len = body.len().to_string();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("Content-Length", len.as_str())
                    .set_body_string(body),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn base_address_selected_and_trailing_slash_appended() {
        // The PackageBaseAddress resource is picked out by @type prefix, and a
        // trailing slash is appended when the advertised id lacks one.
        let server = wiremock::MockServer::start().await;
        mount_service_index(&server, "https://feed.example/base").await;

        let client = reqwest::Client::new();
        let url = get_package_base_address(&client, &server.uri())
            .await
            .expect("https base address should resolve");
        assert_eq!(url, "https://feed.example/base/");
    }

    #[tokio::test]
    async fn base_address_keeps_existing_trailing_slash() {
        let server = wiremock::MockServer::start().await;
        mount_service_index(&server, "https://feed.example/base/").await;

        let client = reqwest::Client::new();
        let url = get_package_base_address(&client, &server.uri())
            .await
            .unwrap();
        assert_eq!(url, "https://feed.example/base/");
    }

    #[tokio::test]
    async fn base_address_missing_resource_errors() {
        // A service index with no PackageBaseAddress resource → NoBaseAddress.
        let server = wiremock::MockServer::start().await;
        let body = r#"{"resources":[{"@id":"https://x/s","@type":"SearchQueryService"}]}"#;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("Content-Length", body.len().to_string().as_str())
                    .set_body_string(body),
            )
            .mount(&server)
            .await;

        let client = reqwest::Client::new();
        let res = get_package_base_address(&client, &server.uri()).await;
        assert!(
            matches!(res, Err(NuGetError::NoBaseAddress)),
            "expected NoBaseAddress, got {res:?}"
        );
    }

    #[tokio::test]
    #[serial_test::serial(al_lsp_http_feed_env)]
    async fn base_address_refuses_plain_http_by_default() {
        // An HTTP PackageBaseAddress must be refused unless explicitly opted in.
        std::env::remove_var("AL_LSP_ALLOW_HTTP_FEED");
        let server = wiremock::MockServer::start().await;
        mount_service_index(&server, "http://insecure.example/base").await;

        let client = reqwest::Client::new();
        let res = get_package_base_address(&client, &server.uri()).await;
        match res {
            Err(NuGetError::Io(e)) => {
                assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
                assert!(e.to_string().contains("not HTTPS"));
            }
            other => panic!("expected Io(InvalidInput) refusing HTTP, got {other:?}"),
        }
    }

    #[tokio::test]
    #[serial_test::serial(al_lsp_http_feed_env)]
    async fn base_address_allows_http_when_opted_in() {
        // With AL_LSP_ALLOW_HTTP_FEED=1 the HTTP base address is accepted.
        std::env::set_var("AL_LSP_ALLOW_HTTP_FEED", "1");
        let server = wiremock::MockServer::start().await;
        mount_service_index(&server, "http://insecure.example/base").await;

        let client = reqwest::Client::new();
        let url = get_package_base_address(&client, &server.uri()).await;
        std::env::remove_var("AL_LSP_ALLOW_HTTP_FEED");
        assert_eq!(url.unwrap(), "http://insecure.example/base/");
    }

    #[tokio::test]
    async fn fetch_metadata_json_propagates_http_error_status() {
        // A 500 from the feed surfaces as an error via error_for_status(),
        // never as a successful deserialisation.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(500)
                    .insert_header("Content-Length", "2")
                    .set_body_string("{}"),
            )
            .mount(&server)
            .await;

        let client = reqwest::Client::new();
        let res: Result<DummyJson, NuGetError> = fetch_metadata_json(&client, &server.uri()).await;
        assert!(res.is_err(), "HTTP 500 must yield an error");
    }
}
