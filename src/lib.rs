//! Zed WASM extension for the AL language.
//!
//! Downloads and verifies the platform build of `al-lsp` from GitHub releases,
//! merges the extension's bundled LSP settings with a worktree's own, and
//! configures the debug adapter (`dap`) that runs `al-lsp` with `--dap` or
//! `--dap-legacy`.

mod dap;
mod dev_binary;
mod settings;

#[cfg(test)]
mod merge_json_test;
#[cfg(test)]
mod release_test;
#[cfg(all(test, al_full_editor))]
mod repo_consistency_test;
#[cfg(test)]
mod settings_test;

#[cfg(al_full_editor)]
use serde_json::json;
#[cfg(any(al_full_editor, test))]
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
#[cfg(al_full_editor)]
use zed_extension_api::settings::ContextServerSettings;
use zed_extension_api::{self as zed, settings::LspSettings, Result};

/// Repository that publishes the extension's `al-lsp` release assets.
const GITHUB_REPO: &str = "Brad-Fullwood/al.language.zed";

/// Release asset listing a SHA-256 for each executable inside each platform
/// archive, one `sha256sum`-style line per file, keyed `<archive>/<binary>`.
/// `checksums.txt` covers the archives themselves and stays exactly
/// `sha256sum -c`-able for a manual download; this one covers the bytes the
/// extension ends up executing, which is what it can actually check (see
/// `verify_extracted_binaries`).
const BINARY_CHECKSUMS_ASSET: &str = "binary-checksums.txt";

/// Prefix of the per-release directories the extension downloads into.
const RELEASE_DIR_PREFIX: &str = "al-lsp-";

struct AlExtension {
    cached_release: Option<CachedRelease>,
    #[cfg(al_full_editor)]
    cached_dotnet_path: Option<(u64, String)>,
}

/// Maximum nesting depth for `merge_json`. Above this, the override
/// value is used as-is. Defends against stack-overflow / DoS from
/// pathologically nested user settings.
#[cfg(any(al_full_editor, test))]
const MERGE_JSON_MAX_DEPTH: u32 = 64;

/// Validate that a GitHub release version is safe to interpolate into a
/// filesystem path. Allows the chars a normal semver tag uses
/// (`0-9`, `a-z`, `A-Z`, `.`, `-`, `_`, `+`) and nothing else. Any `..` is
/// rejected too, since it names the parent directory. An empty string is
/// rejected.
fn is_safe_version(v: &str) -> bool {
    !v.is_empty()
        && !v.contains("..")
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
}

/// The one error for a release that cannot be used. Two routes fix it: install
/// from the repository, or publish a release that matches this extension.
/// `make install` does not run on Windows, so there the text names a clone of
/// a published release tag, which brings an extension whose release exists.
fn release_unavailable_message(tag: &str, underlying: &str, windows: bool) -> String {
    if !cfg!(al_full_editor) {
        return format!(
            "AL Debugger needs the matching al-lsp release {tag} ({underlying}). \
             Check https://github.com/{GITHUB_REPO}/releases for this version and platform."
        );
    }
    let route = if windows {
        format!(
            "`make install` does not run on Windows. Choose a tag listed at \
             https://github.com/{GITHUB_REPO}/releases, run `git clone \
             --recurse-submodules --branch <that tag> https://github.com/{GITHUB_REPO}`, \
             then run `zed: install dev extension` and choose that clone."
        )
    } else {
        format!(
            "Either run `make install` (or `make install-files` if already built) in the \
             extension repo, which installs the matching al-lsp into the extension's \
             work directory (uninstalling the extension in Zed clears it), or use a \
             release tagged {tag} from https://github.com/{GITHUB_REPO}/releases."
        )
    };
    format!(
        "No usable al-lsp release {tag} for this extension ({underlying}). {route} \
         The extension ignores `lsp.\"al-lsp\".binary.path` and `binary.arguments`, \
         because Zed hands them over merged with a worktree's own settings and they \
         name a program to run."
    )
}

#[cfg(al_full_editor)]
#[cfg_attr(not(zed_api_0_8), allow(dead_code))]
fn al_settings_schema() -> Option<Value> {
    Some(
        serde_json::from_str(include_str!("../schemas/settings.json"))
            .expect("bundled AL settings schema must be valid JSON"),
    )
}

/// Deep-merge `overrides` into `base`, returning the merged result.
#[cfg(any(al_full_editor, test))]
fn merge_json(base: &Value, overrides: &Value) -> Value {
    merge_json_inner(base, overrides, 0)
}

#[cfg(any(al_full_editor, test))]
fn merge_json_inner(base: &Value, overrides: &Value, depth: u32) -> Value {
    if depth >= MERGE_JSON_MAX_DEPTH {
        return overrides.clone();
    }
    match (base, overrides) {
        (Value::Object(base_obj), Value::Object(override_obj)) => {
            let mut merged = base_obj.clone();
            for (key, override_value) in override_obj {
                if let Some(slot) = merged.get_mut(key) {
                    *slot = merge_json_inner(slot, override_value, depth + 1);
                } else {
                    merged.insert(key.clone(), override_value.clone());
                }
            }
            Value::Object(merged)
        }
        (_, override_value) => override_value.clone(),
    }
}

/// The file an earlier extension version wrote to record the `al-lsp` it
/// found on PATH. PATH is no longer consulted, so the file is only removed.
const LEGACY_PATH_RECORD: &str = "al-lsp-on-path";

/// The tag of the release that belongs to this extension build: `v` plus the
/// cargo version before the `+git.` part of the build stamp.
pub fn release_tag(extension_build: &str) -> String {
    let version = extension_build.split('+').next().unwrap_or(extension_build);
    format!("v{version}")
}

/// Look up one file's expected digest in a `sha256sum`-style listing. Accepts
/// the two separators `sha256sum` emits (`  ` for text mode, ` *` for binary
/// mode) and tolerates the CRLF line endings PowerShell writes on Windows.
pub fn expected_sha256<'a>(listing: &'a str, name: &str) -> Option<&'a str> {
    listing.lines().find_map(|line| {
        let line = line.trim();
        let (digest, rest) = line.split_once(' ')?;
        let file = rest.trim_start_matches([' ', '*']);
        (file == name
            && digest.len() == 64
            && digest.chars().all(|c| c.is_ascii_hexdigit())
            && !digest.chars().any(|c| c.is_ascii_uppercase()))
        .then_some(digest)
    })
}

/// Check the extracted `bridge/` files of `asset_name` against the listing.
///
/// al-lsp loads `bridge/AlBridge.dll` and the assemblies beside it into its own
/// process, so a substituted bridge inside an otherwise good archive ran with
/// the verified executable. Every file must be listed with a matching digest,
/// and every listed file must be there. A listing with no `bridge/` entry is an
/// error: the bridge would load with nothing to check it against.
pub fn check_bridge_files(
    listing: &str,
    asset_name: &str,
    files: &[(String, Vec<u8>)],
) -> std::result::Result<(), String> {
    require_bridge_entries(listing, asset_name)?;
    let digests: Vec<(String, String)> = files
        .iter()
        .map(|(relative, bytes)| (relative.clone(), sha256_hex(bytes)))
        .collect();
    check_listed_files(
        listing,
        asset_name,
        &format!("{asset_name}/bridge/"),
        &digests,
    )
}

/// Check every extracted file of `asset_name` against the listing.
///
/// `files` holds each regular file of the extracted archive as `(path relative
/// to the archive root, SHA-256 in lower case hex)`. Every file must be listed
/// with that digest, and every file the listing names for this archive must be
/// there. A file the listing does not name is refused, whichever folder it is
/// in, so the installed directory holds the published files and nothing else.
/// The bridge rule of [`check_bridge_files`] applies as well.
pub fn check_stage_files(
    listing: &str,
    asset_name: &str,
    files: &[(String, String)],
) -> std::result::Result<(), String> {
    require_bridge_entries(listing, asset_name)?;
    check_listed_files(listing, asset_name, &format!("{asset_name}/"), files)
}

/// The names the listing gives that start with `prefix`.
fn listed_names<'a>(listing: &'a str, prefix: &str) -> Vec<&'a str> {
    listing
        .lines()
        .filter_map(|line| {
            let (_, rest) = line.trim().split_once(' ')?;
            let name = rest.trim_start_matches([' ', '*']);
            name.starts_with(prefix).then_some(name)
        })
        .collect()
}

fn require_bridge_entries(listing: &str, asset_name: &str) -> std::result::Result<(), String> {
    let prefix = format!("{asset_name}/bridge/");
    if listed_names(listing, &prefix).is_empty() {
        return Err(format!(
            "{BINARY_CHECKSUMS_ASSET} lists no file under {prefix}, so the bridge cannot be verified and is not loaded"
        ));
    }
    Ok(())
}

/// `files` are `(path relative to the archive root, SHA-256 hex)`. Each must be
/// listed with that digest, and each listed name under `prefix` must be in
/// `files`.
fn check_listed_files(
    listing: &str,
    asset_name: &str,
    prefix: &str,
    files: &[(String, String)],
) -> std::result::Result<(), String> {
    for (relative, actual) in files {
        let key = format!("{asset_name}/{relative}");
        let expected = expected_sha256(listing, &key).ok_or_else(|| {
            format!(
                "{key} is not in {BINARY_CHECKSUMS_ASSET}, so it cannot be verified and is not \
                 loaded"
            )
        })?;
        if actual != expected {
            return Err(format!(
                "Checksum mismatch for {relative} from {asset_name}: expected {expected}, got \
                 {actual}."
            ));
        }
    }
    for name in listed_names(listing, prefix) {
        if !files
            .iter()
            .any(|(relative, _)| format!("{asset_name}/{relative}") == name)
        {
            return Err(format!(
                "{name} is listed in {BINARY_CHECKSUMS_ASSET} but was not extracted"
            ));
        }
    }
    Ok(())
}

/// Every file below the extracted archive `dir`, as `(path relative to dir,
/// SHA-256 hex)`. The downloaded listing at the root is left out: it is the
/// list the others are checked against. A link is refused, because the digest
/// of the file it points at says nothing about what the archive holds. Each
/// file is hashed in blocks, so a large member is never held in memory whole.
pub fn read_stage_digests(dir: &str) -> std::result::Result<Vec<(String, String)>, String> {
    release_files(dir, sha256_file)
}

// Walk the same relative names for the digest check and the in-session cache.
fn release_files<T>(
    dir: &str,
    inspect: impl Fn(&std::path::Path) -> Result<T>,
) -> Result<Vec<(String, T)>> {
    let base = std::path::Path::new(dir);
    if !fs::symlink_metadata(base).is_ok_and(|m| m.is_dir()) {
        return Err(format!("{dir} is not a release directory"));
    }
    let mut files = Vec::new();
    let mut stack = vec![base.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let entries = fs::read_dir(&directory)
            .map_err(|e| format!("Failed to read {}: {e}", directory.display()))?;
        for entry in entries {
            let entry =
                entry.map_err(|e| format!("Failed to read {}: {e}", directory.display()))?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|e| format!("Failed to inspect {}: {e}", path.display()))?;
            if !file_type.is_file() && !file_type.is_dir() {
                return Err(format!(
                    "{} is a link or special file, so the downloaded archive is refused",
                    path.display()
                ));
            }
            if file_type.is_dir() {
                stack.push(path);
                continue;
            }
            let relative = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if relative == BINARY_CHECKSUMS_ASSET {
                continue;
            }
            files.push((relative, inspect(&path)?));
        }
    }
    Ok(files)
}

fn sha256_file(path: &std::path::Path) -> std::result::Result<String, String> {
    use std::io::Read;
    let mut file =
        fs::File::open(path).map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut block = vec![0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut block)
            .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&block[..read]);
    }
    Ok(hex_digest(&hasher.finalize()))
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex_digest(&Sha256::digest(bytes))
}

fn hex_digest(digest: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

fn remove_dir_if_present(dir: &str) -> std::result::Result<(), String> {
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Failed to remove {dir}: {error}")),
    }
}

/// Marks a staging directory: `<version_dir>.partial-<nonce>`.
const STAGING_MARKER: &str = ".partial";

/// A staging directory left this long belongs to an install that stopped,
/// for example at a restart during extraction, and the next prune removes it.
/// A younger one may belong to another extension instance that is installing.
const STALE_STAGING: std::time::Duration = std::time::Duration::from_secs(3600);

/// A staging directory name for one install attempt of `version_dir`. Two
/// extension instances that share the work directory use different names.
fn staging_dir_name(version_dir: &str) -> String {
    use std::hash::{BuildHasher, Hash, Hasher};
    static ATTEMPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    // RandomState is seeded from the system's random source.
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    std::time::SystemTime::now().hash(&mut hasher);
    ATTEMPT
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        .hash(&mut hasher);
    format!("{version_dir}{STAGING_MARKER}-{:016x}", hasher.finish())
}

/// Install a release into `version_dir`. `stage` downloads and verifies it
/// into the staging directory it is given, and `complete` tells whether a
/// release directory holds both programs. The staging directory is removed
/// unless it became `version_dir`.
fn install_release(
    version_dir: &str,
    stage: impl FnOnce(&str) -> Result<()>,
    complete: impl Fn(&str) -> bool,
    verify_winner: impl FnOnce(&str, &str) -> Result<()>,
) -> Result<()> {
    // create_dir reserves a name even if two WASM instances suggest the same one.
    let staging = loop {
        let name = staging_dir_name(version_dir);
        match fs::create_dir(&name) {
            Ok(()) => break name,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("Cannot create {name}: {error}")),
        }
    };
    let result = stage(&staging)
        .and_then(|()| commit_release_dir(&staging, version_dir, complete))
        .and_then(|published| {
            if published {
                Ok(())
            } else {
                verify_winner(&staging, version_dir)
            }
        });
    let _ = remove_dir_if_present(&staging);
    result
}

/// Move the verified `staging` directory to `final_dir`.
///
/// When `final_dir` exists and is complete, another instance installed the
/// same release first. Only verified directories are moved there, and that
/// instance may be running from it, so it is kept and `staging` is left for
/// the caller to remove. An incomplete `final_dir` is replaced.
fn commit_release_dir(
    staging: &str,
    final_dir: &str,
    complete: impl Fn(&str) -> bool,
) -> std::result::Result<bool, String> {
    if !std::path::Path::new(staging).is_dir() {
        return Err(format!(
            "{staging} is missing, so the release was not installed"
        ));
    }
    let publish = || {
        fs::rename(staging, final_dir)
            .map_err(|error| format!("Failed to move {staging} to {final_dir}: {error}"))
    };
    if publish().is_ok() {
        return Ok(true);
    }
    if complete(final_dir) {
        return Ok(false);
    }
    // WASI has no portable process lock. Move the incomplete directory
    // aside in one rename instead of holding a marker across a removal.
    // A restart can reuse an empty repair folder, or publish directly if
    // the previous attempt already moved the incomplete release.
    let repairs = format!("{final_dir}.partial-repair");
    match fs::create_dir(&repairs) {
        Ok(()) => {}
        Err(error)
            if error.kind() == std::io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(&repairs).is_ok_and(|meta| meta.is_dir()) => {}
        Err(error) => return Err(format!("Cannot repair {final_dir}: {error}")),
    }
    // Pick the slot BEFORE checking the target. Two writers observing the
    // same incomplete release will use the same slot. The first move fills
    // it, so a late rename cannot move the new winner over it. Keep these
    // folders until stale staging is pruned.
    let slot = fs::read_dir(&repairs)
        .map_err(|error| format!("Cannot inspect {repairs}: {error}"))?
        .count();
    let displaced = format!("{repairs}/{slot}");
    if std::path::Path::new(final_dir).is_dir() && !complete(final_dir) {
        if let Err(error) = fs::rename(final_dir, &displaced) {
            if !std::path::Path::new(&displaced).is_dir() && !complete(final_dir) {
                return Err(format!("Cannot move incomplete {final_dir} aside: {error}"));
            }
        }
    }
    match publish() {
        Ok(()) => Ok(true),
        Err(_) if complete(final_dir) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Remove every release directory in `dir` other than `keep`, and every
/// staging directory older than [`STALE_STAGING`]. A failure here only leaves
/// an obsolete directory.
fn prune_release_dirs_in(dir: &str, keep: &str) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(RELEASE_DIR_PREFIX) || name == keep {
            continue;
        }
        if name.contains(STAGING_MARKER) {
            let fresh = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_none_or(|age| age < STALE_STAGING);
            if fresh {
                continue;
            }
        }
        let _ = fs::remove_dir_all(entry.path());
    }
}

/// The largest checksum listing an install reads. A release lists a few
/// dozen files at about 100 bytes a line.
const MAX_CHECKSUM_LISTING_BYTES: u64 = 1024 * 1024;

/// The text of the downloaded checksum listing at `path`, read up to `cap`
/// bytes from one open of a regular file.
fn read_checksum_listing(path: &str, cap: u64) -> Result<String> {
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return Err(format!("verify release: {path} is not a regular file"));
    }
    let file = fs::File::open(path).map_err(|e| format!("Failed to read {path}: {e}"))?;
    let is_file = file
        .metadata()
        .map_err(|e| format!("Failed to read {path}: {e}"))?
        .is_file();
    if !is_file {
        return Err(format!(
            "verify release: {path} is not a regular file, so the release was not installed"
        ));
    }
    read_listing_from(file, path, cap)
}

fn read_listing_from(file: impl std::io::Read, path: &str, cap: u64) -> Result<String> {
    use std::io::Read;

    let mut bytes = Vec::new();
    file.take(cap.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Failed to read {path}: {e}"))?;
    if bytes.len() as u64 > cap {
        return Err(format!(
            "verify release: {path} is larger than the limit of {cap} bytes, so the release \
             was not installed"
        ));
    }
    String::from_utf8(bytes).map_err(|e| format!("Failed to read {path}: {e}"))
}

/// The checksum file of `release`. Without it the executables cannot be
/// verified, so the release is refused instead of installed unchecked.
fn checksums_asset(release: &zed::GithubRelease) -> Result<&zed::GithubReleaseAsset> {
    release
        .assets
        .iter()
        .find(|asset| asset.name == BINARY_CHECKSUMS_ASSET)
        .ok_or_else(|| {
            format!(
                "Release {} publishes no {BINARY_CHECKSUMS_ASSET}, so its executables cannot be verified. Nothing was made executable.",
                release.version
            )
        })
}

fn binary_names(os: zed::Os) -> (&'static str, &'static str) {
    match os {
        zed::Os::Windows => ("al-lsp.exe", "al-explorer.exe"),
        _ => ("al-lsp", "al-explorer"),
    }
}

// Apply the same minimum contents to a fresh archive and a saved release.
// A truncated listing must not turn missing bridge files into an optional feature.
fn require_release_files(dir: &str, server: &str, explorer: &str) -> Result<()> {
    for member in [
        server,
        explorer,
        "bridge/AlBridge.dll",
        "bridge/AlBridge.runtimeconfig.json",
    ] {
        let path = format!("{dir}/{member}");
        if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() > 0) {
            return Err(format!(
                "Release requires a nonempty regular file at {path}"
            ));
        }
    }
    Ok(())
}

// Zed may ask for the language server, MCP and debugger in one session.
// Hash once per session. If any file changes, repeat the full offline check.
#[derive(PartialEq)]
struct CachedRelease {
    dir: String,
    listing: String,
    files: Vec<(String, (u64, std::time::SystemTime))>,
}

impl CachedRelease {
    fn snapshot(dir: &str) -> Option<Self> {
        let mut files = release_files(dir, |path| {
            let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
            Ok((meta.len(), meta.modified().map_err(|e| e.to_string())?))
        })
        .ok()?;
        files.sort_unstable();
        let listing = read_checksum_listing(
            &format!("{dir}/{BINARY_CHECKSUMS_ASSET}"),
            MAX_CHECKSUM_LISTING_BYTES,
        )
        .ok()?;
        Some(Self {
            dir: dir.to_owned(),
            listing,
            files,
        })
    }

    fn unchanged_path(&self, os: zed::Os) -> Option<String> {
        (Self::snapshot(&self.dir)? == *self)
            .then(|| format!("{}/{}", self.dir, binary_names(os).0))
    }
}

/// The Zed host calls the release route makes. The `zed::` imports run only
/// in the wasm build, so a host test passes a fake that serves local files.
trait ReleaseHost {
    fn release_by_tag(&self, repo: &str, tag: &str) -> Result<zed::GithubRelease>;
    fn download_file(&self, url: &str, path: &str, kind: zed::DownloadedFileType) -> Result<()>;
    fn make_file_executable(&self, path: &str) -> Result<()>;
}

/// [`ReleaseHost`] through the Zed extension API.
struct ZedHost;

impl ReleaseHost for ZedHost {
    fn release_by_tag(&self, repo: &str, tag: &str) -> Result<zed::GithubRelease> {
        zed::github_release_by_tag_name(repo, tag)
    }

    fn download_file(&self, url: &str, path: &str, kind: zed::DownloadedFileType) -> Result<()> {
        zed::download_file(url, path, kind)
    }

    fn make_file_executable(&self, path: &str) -> Result<()> {
        zed::make_file_executable(path)
    }
}

impl AlExtension {
    /// Check a previous install against the saved listing for this platform.
    /// A damaged cache follows the same staged repair path as a missing file.
    fn downloaded_release(version_dir: &str, os: zed::Os, asset_name: &str) -> Option<String> {
        let (server, explorer) = binary_names(os);
        let listing = read_checksum_listing(
            &format!("{version_dir}/{BINARY_CHECKSUMS_ASSET}"),
            MAX_CHECKSUM_LISTING_BYTES,
        )
        .ok()?;
        require_release_files(version_dir, server, explorer).ok()?;
        check_stage_files(&listing, asset_name, &read_stage_digests(version_dir).ok()?).ok()?;
        Some(format!("{version_dir}/{server}"))
    }

    /// Compare every extracted file against the release's published digests
    /// before anything is made executable or spawned. A file the list does not
    /// name, a missing file and a changed file each refuse the install.
    ///
    /// `download_file` extracts a `.tar.gz`/`.zip` and does not keep the
    /// archive, and the 0.7 extension API has no way to unpack a local file,
    /// so the archive digests in `checksums.txt` cannot be checked on this
    /// path. `binary-checksums.txt` covers the extracted files instead,
    /// which is a stronger check: it is the bytes that actually run.
    ///
    /// Returns an error when the release publishes no such asset. The asset list
    /// comes from the GitHub API rather than the asset CDN, so its absence is not
    /// something a tampered download can fake.
    fn verify_extracted_binaries(
        host: &impl ReleaseHost,
        release: &zed::GithubRelease,
        asset_name: &str,
        extracted: &[(&str, &str)],
        version_dir: &str,
    ) -> Result<()> {
        let asset = checksums_asset(release)?;

        let listing_path = format!("{version_dir}/{BINARY_CHECKSUMS_ASSET}");
        host.download_file(
            &asset.download_url,
            &listing_path,
            zed::DownloadedFileType::Uncompressed,
        )
        .map_err(|e| format!("Failed to download {BINARY_CHECKSUMS_ASSET}: {e}"))?;
        let listing = read_checksum_listing(&listing_path, MAX_CHECKSUM_LISTING_BYTES)?;

        // The listing has to name both programs. Their digests are compared
        // below with every other file of the archive.
        for (member, _) in extracted {
            let key = format!("{asset_name}/{member}");
            if expected_sha256(&listing, &key).is_none() {
                return Err(format!(
                    "{BINARY_CHECKSUMS_ASSET} for release {} has no SHA-256 for {key}, so the \
                     downloaded {member} cannot be verified",
                    release.version
                ));
            }
        }

        let stage = read_stage_digests(version_dir)?;
        check_stage_files(&listing, asset_name, &stage).map_err(|error| {
            format!(
                "{error} The files from {asset_name} do not match the digests published with \
                 release {}. Nothing was made executable.",
                release.version
            )
        })?;
        Ok(())
    }

    /// Resolves an explicit, cached, installed, or downloadable `al-lsp` binary.
    fn find_or_download_binary(
        &mut self,
        status_id: Option<&zed::LanguageServerId>,
        user_configured_path: Option<&str>,
    ) -> Result<String> {
        // `user_configured_path` is always `None` today, because
        // `settings::resolve_server_launch` returns `program: None` for every input. The
        // parameter is kept as the one place a program could enter, which
        // `settings_test::settings_cannot_choose_the_language_server_program_or_its_arguments`
        // checks.
        if let Some(path) = user_configured_path {
            return Ok(path.to_string());
        }

        // Only the local editor supports a managed dev build. The debugger
        // package always uses the release cache or a verified download.
        // Order: the managed copy `make install` writes to dev/, then the
        // session cache, then the GitHub release. PATH is not consulted: a
        // stale al-lsp there ran silently against a newer extension. Standard
        // route checked: Zed's `worktree.which` is what that lookup used, and
        // it cannot say which build it found, so it is dropped.
        let (os, arch) = zed::current_platform();
        let dev = if cfg!(al_full_editor) {
            let _ = fs::remove_file(LEGACY_PATH_RECORD);
            dev_binary::find_dev_binary(std::path::Path::new(""), matches!(os, zed::Os::Windows))
        } else {
            None
        };
        if let Some(note) = dev
            .as_ref()
            .and_then(|dev| dev.stale_note(dev_binary::EXTENSION_BUILD))
        {
            eprintln!("{note}");
        }
        let cached = self
            .cached_release
            .as_ref()
            .and_then(|cache| cache.unchanged_path(os));
        if let Some(path) = dev_binary::known_binary(dev.as_ref(), cached) {
            return Ok(path);
        }
        self.cached_release = None;

        self.download_matching_release(&ZedHost, "", status_id, os, arch)
    }

    /// The release route, kept apart so it can be removed on its own: the
    /// release tagged with this extension's own version (never "latest"), as
    /// installed from Zed's extension UI. A copy already on disk is used
    /// without a network call. Any other version's directory is deleted. When
    /// the release is missing or the download fails, one error names the
    /// version and both routes (see `release_unavailable_message`).
    ///
    /// `work_dir` is put before the release folder name. Zed runs the
    /// extension in its work folder, so it passes "".
    fn download_matching_release(
        &mut self,
        host: &impl ReleaseHost,
        work_dir: &str,
        status_id: Option<&zed::LanguageServerId>,
        os: zed::Os,
        arch: zed::Architecture,
    ) -> Result<String> {
        let tag = release_tag(dev_binary::EXTENSION_BUILD);
        let windows = matches!(os, zed::Os::Windows);
        if !is_safe_version(&tag) {
            return Err(release_unavailable_message(
                &tag,
                "the version is not a valid tag",
                windows,
            ));
        }
        let unavailable = |why: &str| release_unavailable_message(&tag, why, windows);
        let version_name = format!("{RELEASE_DIR_PREFIX}{tag}");
        let version_dir = format!("{work_dir}{version_name}");
        let prune = || {
            prune_release_dirs_in(
                if work_dir.is_empty() { "." } else { work_dir },
                &version_name,
            )
        };
        let arch_name = match arch {
            zed::Architecture::Aarch64 => "aarch64",
            #[cfg(not(zed_api_0_8))]
            zed::Architecture::X86 => "x86",
            zed::Architecture::X8664 => "x86_64",
        };
        let (asset_name, archive_type) = match os {
            zed::Os::Mac => (
                format!("al-macos-{arch_name}.tar.gz"),
                zed::DownloadedFileType::GzipTar,
            ),
            zed::Os::Linux => (
                format!("al-linux-{arch_name}.tar.gz"),
                zed::DownloadedFileType::GzipTar,
            ),
            zed::Os::Windows => (
                format!("al-windows-{arch_name}.zip"),
                zed::DownloadedFileType::Zip,
            ),
        };

        if let Some(binary_path) = Self::downloaded_release(&version_dir, os, &asset_name) {
            prune();
            self.cached_release = CachedRelease::snapshot(&version_dir);
            return Ok(binary_path);
        }

        if let Some(id) = status_id {
            zed::set_language_server_installation_status(
                id,
                &zed::LanguageServerInstallationStatus::CheckingForUpdate,
            );
        }
        let release = host
            .release_by_tag(GITHUB_REPO, &tag)
            .map_err(|error| unavailable(&error))?;

        let asset = release
            .assets
            .iter()
            .find(|a| a.name == asset_name)
            .ok_or_else(|| unavailable(&format!("the release has no asset {asset_name}")))?;

        let (binary_name, explorer_name) = binary_names(os);
        // zed_extension_api 0.7 has no atomic install. The archive is extracted
        // into a staging directory of this attempt, and only a fully verified
        // one is renamed to `version_dir`, so rejected bytes never sit where
        // the cache looks, and two instances that share the work directory do
        // not write into the same staging directory.
        if let Some(id) = status_id {
            zed::set_language_server_installation_status(
                id,
                &zed::LanguageServerInstallationStatus::Downloading,
            );
        }

        let stage = |staging_dir: &str| -> Result<()> {
            let staged_binary = format!("{staging_dir}/{binary_name}");
            let staged_explorer = format!("{staging_dir}/{explorer_name}");
            host.download_file(&asset.download_url, staging_dir, archive_type)
                .map_err(|e| unavailable(&format!("download failed: {e}")))?;

            require_release_files(staging_dir, binary_name, explorer_name)?;

            // Verify before anything becomes executable.
            let extracted = [
                (binary_name, staged_binary.as_str()),
                (explorer_name, staged_explorer.as_str()),
            ];
            Self::verify_extracted_binaries(host, &release, &asset_name, &extracted, staging_dir)?;

            for (tool, path) in [
                ("al-lsp", &staged_binary),
                ("al-explorer", &staged_explorer),
            ] {
                host.make_file_executable(path)
                    .map_err(|e| format!("Failed to make {tool} executable: {e}"))?;
            }
            Ok(())
        };
        install_release(
            &version_dir,
            stage,
            |dir| Self::downloaded_release(dir, os, &asset_name).is_some(),
            |staging, winner| {
                // Use our own verified listing, never the other writer's copy.
                let listing = read_checksum_listing(
                    &format!("{staging}/{BINARY_CHECKSUMS_ASSET}"),
                    MAX_CHECKSUM_LISTING_BYTES,
                )?;
                check_stage_files(&listing, &asset_name, &read_stage_digests(winner)?)
            },
        )?;

        let binary_path = format!("{version_dir}/{binary_name}");
        prune();

        self.cached_release = CachedRelease::snapshot(&version_dir);
        Ok(binary_path)
    }
}

impl zed::Extension for AlExtension {
    fn new() -> Self {
        Self {
            cached_release: None,
            #[cfg(al_full_editor)]
            cached_dotnet_path: None,
        }
    }

    #[cfg(al_full_editor)]
    fn language_server_command(
        &mut self,
        language_server_id: &zed::LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<zed::Command> {
        let settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree)?;

        // `binary.path` and `binary.arguments` choose a program and its
        // command line, and Zed hands them over merged, with no way to tell a
        // user-written value from one a cloned repository wrote. Both are
        // ignored. See `settings::resolve_server_launch`.
        let launch = settings::resolve_server_launch(
            settings.binary.as_ref().and_then(|b| b.path.as_deref()),
            settings
                .binary
                .as_ref()
                .and_then(|b| b.arguments.as_deref()),
            settings.settings.as_ref(),
        );

        let worktree_root = worktree.root_path();
        let dotnet_path = settings::child_dotnet_path(settings.settings.as_ref(), &worktree_root);
        self.cached_dotnet_path = dotnet_path.map(|path| (worktree.id(), path));

        let binary_path =
            self.find_or_download_binary(Some(language_server_id), launch.program.as_deref())?;

        Ok(zed::Command {
            command: binary_path,
            args: dev_binary::with_extension_build(launch.args, dev_binary::EXTENSION_BUILD),
            env: settings::child_env(settings.settings.as_ref(), &worktree_root),
        })
    }

    #[cfg(al_full_editor)]
    fn language_server_initialization_options(
        &mut self,
        language_server_id: &zed::LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<serde_json::Value>> {
        let lsp_settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree)?;
        Ok(Some(settings::build_initialization_options(
            &worktree.root_path(),
            lsp_settings.settings.as_ref(),
            lsp_settings.initialization_options.as_ref(),
        )))
    }

    // `language_server_workspace_configuration_schema` and
    // `language_server_initialization_options_schema` drive settings.json
    // autocomplete + validation for the AL settings block. They exist only on
    // the 0.8.x+ extension API, so they are gated behind the `zed_api_0_8` cfg
    // that `build.rs` sets when Cargo.lock resolves zed_extension_api to 0.8.0+
    // (via `scripts/use-api.sh dev`). On the committed/published 0.7.0 build
    // (loads on Stable Zed, accepted by the registry) the cfg is off
    // and these compile out — same artifact as before. Schema content lives in
    // schemas/settings.json; see `al_settings_schema`.
    #[cfg(all(al_full_editor, zed_api_0_8))]
    fn language_server_workspace_configuration_schema(
        &mut self,
        _language_server_id: &zed::LanguageServerId,
        _worktree: &zed::Worktree,
    ) -> Option<serde_json::Value> {
        al_settings_schema()
    }

    #[cfg(all(al_full_editor, zed_api_0_8))]
    fn language_server_initialization_options_schema(
        &mut self,
        _language_server_id: &zed::LanguageServerId,
        _worktree: &zed::Worktree,
    ) -> Option<serde_json::Value> {
        // initialization_options is `{ "workspacePath": …, "al": <settings> }`
        // (see language_server_initialization_options), so the AL settings
        // schema is nested under the "al" property.
        al_settings_schema().map(|schema| {
            json!({
                "type": "object",
                "properties": { "al": schema }
            })
        })
    }

    #[cfg(al_full_editor)]
    fn language_server_workspace_configuration(
        &mut self,
        language_server_id: &zed::LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<serde_json::Value>> {
        // User overrides only — workspace root is already provided via rootUri in initialize
        let mut al_config = json!({});

        if let Ok(lsp_settings) = LspSettings::for_worktree(language_server_id.as_ref(), worktree) {
            if let Some(user_settings) = &lsp_settings.settings {
                al_config = settings::apply_al_settings_to_config(&al_config, user_settings);
            }
        }

        Ok(Some(json!({ "al": al_config })))
    }

    #[cfg(al_full_editor)]
    fn context_server_command(
        &mut self,
        context_server_id: &zed::ContextServerId,
        project: &zed::Project,
    ) -> Result<zed::Command> {
        // Same resolver as the language server: the managed dev/ copy, else
        // the release. It needs no worktree. The path is made absolute because
        // Zed resolves only the program against the extension's directory.
        let path = self.find_or_download_binary(None, None)?;
        let command = std::env::current_dir()
            .map(|dir| dir.join(&path).to_string_lossy().into_owned())
            .unwrap_or(path);
        let args =
            dev_binary::with_extension_build(vec!["mcp".to_string()], dev_binary::EXTENSION_BUILD);

        // A `Project` cannot read the worktree-scoped `lsp."al-lsp".settings`, so
        // this context server's own `al.dotnetPath` comes first. The path cached
        // by `language_server_command` counts only when its worktree is in this
        // project.
        let own_dotnet_path =
            ContextServerSettings::for_project(context_server_id.as_ref(), project)
                .ok()
                .and_then(|settings| settings.settings)
                .and_then(|settings| settings::resolve_dotnet_path(Some(&settings)));
        let dotnet_path = own_dotnet_path.or_else(|| {
            self.cached_dotnet_path
                .as_ref()
                .filter(|(id, _)| project.worktree_ids().contains(id))
                .map(|(_, path)| path.clone())
        });

        Ok(zed::Command {
            command,
            args,
            env: settings::dotnet_env(dotnet_path),
        })
    }

    fn get_dap_binary(
        &mut self,
        _adapter_name: String,
        config: zed::DebugTaskDefinition,
        _user_provided_debug_adapter_path: Option<String>,
        worktree: &zed::Worktree,
    ) -> Result<zed::DebugAdapterBinary> {
        // Resolve al-lsp via the managed dev/ copy (local editor only) →
        // in-memory session cache → on-disk cached download (offline) → GitHub
        // release download. No LanguageServerId exists on the DAP path (and the
        // released API has no way to construct one), so the `status_id`
        // argument is `None` here and no download status is shown.
        //
        // The adapter path comes from the debug scenario, which a repository's
        // `.zed/debug.json` writes, and it names the program to run. Same rule
        // as `binary.path`: ignored. See `settings::resolve_server_launch`.
        let al_lsp_path = dap::absolute_adapter_path(
            self.find_or_download_binary(None, None)?,
            std::env::current_dir().ok().as_deref(),
        );

        // Read the same lsp."al-lsp".settings block the LSP uses so the
        // al.useOfficialDap toggle lives alongside al.useOfficialLsp. The DAP
        // path has no LanguageServerId, so key the lookup on the server id.
        let lsp_settings = LspSettings::for_worktree("al-lsp", worktree)?;
        let user_settings = lsp_settings.settings.as_ref();
        dap::build_dap_binary(config, al_lsp_path, worktree.root_path(), user_settings)
    }

    fn dap_request_kind(
        &mut self,
        _adapter_name: String,
        config: serde_json::Value,
    ) -> Result<zed::StartDebuggingRequestArgumentsRequest> {
        dap::dap_request_kind(config)
    }

    fn dap_config_to_scenario(&mut self, config: zed::DebugConfig) -> Result<zed::DebugScenario> {
        dap::dap_config_to_scenario(config)
    }

    #[cfg(al_full_editor)]
    fn dap_locator_create_scenario(
        &mut self,
        _locator_name: String,
        _build_task: zed::TaskTemplate,
        _resolved_label: String,
        _debug_adapter_name: String,
    ) -> Option<zed::DebugScenario> {
        // Do not auto-generate debug scenarios — server/instance values are project-specific
        // and cannot be guessed. Users should configure debug scenarios manually via
        // `.zed/debug.json` with their BC server address and instance name.
        None
    }
}

zed::register_extension!(AlExtension);
